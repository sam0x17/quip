//! The upstream 1.8.0 extension selector
//! (`modes/interactive/components/extension-selector.js`), which upstream uses for
//! its own questions too: `/import`'s confirmation and the missing working
//! directory choice. Rendering is pure; the caller owns the dock and routes
//! keys here. mcp-reload's framed menus and select lists join this module.
//! See ../UPSTREAM-LICENSE for the upstream MIT notice.

use crate::{
    palette::role,
    transcript::{span_rows, text_rows},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    style::Modifier,
    text::{Line, Span},
};
use std::ops::Range;

/// The upstream TUI's default `tui.select.confirm` keys, shown until keymaps load from settings.
pub(crate) const CONFIRM_KEY: &str = "enter";
/// The upstream TUI's default `tui.select.cancel` keys.
pub(crate) const CANCEL_KEY: &str = "escape/ctrl+c";
/// The extension selector's visible rows.
const SELECTOR_ROWS: usize = 10;

/// What a key did to a [`Selector`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectorKey {
    /// Not a selector key.
    Ignored,
    /// The selection moved, or stayed at a list end.
    Moved,
    /// Enter or Ctrl+J: act on [`Selector::selected_index`].
    Confirm,
    /// Escape or Ctrl+C.
    Cancel,
    /// Ctrl+O, which the upstream selector in a chat passes on to expand tool output.
    ToggleTools,
}

/// The upstream selector: a title over a list of options. Long titles and options
/// wrap as the upstream TUI's `Text` wraps them, at word boundaries with one column of
/// padding, continuing at the padding column; a line break in the title
/// starts a new row, as in the upstream confirmations.
///
/// mcp-reload §3.9 specifies this selector with "no wrap", but upstream 1.8.0
/// wraps both, as `.local/verification/env-missing-cwd-*.py` show at 50
/// columns. The wrapping stays when the rest of §3.9 joins this module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Selector {
    title: String,
    options: Vec<String>,
    selected: usize,
}

impl Selector {
    pub(crate) fn new(title: impl Into<String>, options: Vec<String>) -> Self {
        Self {
            title: title.into(),
            options,
            selected: 0,
        }
    }

    pub(crate) fn selected_index(&self) -> usize {
        self.selected
    }

    /// The upstream keys: Up or `k` and Down or `j` stop at the list ends, Enter or a
    /// line feed confirms, Escape or Ctrl+C cancels.
    pub(crate) fn key(&mut self, key: KeyEvent) -> SelectorKey {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let plain = !control && !alt;
        match key.code {
            KeyCode::Char('o') if control && !alt => SelectorKey::ToggleTools,
            KeyCode::Up | KeyCode::Char('k') if plain => {
                self.selected = self.selected.saturating_sub(1);
                SelectorKey::Moved
            }
            KeyCode::Down | KeyCode::Char('j') if plain => {
                self.selected = (self.selected + 1).min(self.options.len().saturating_sub(1));
                SelectorKey::Moved
            }
            KeyCode::Enter if plain && !self.options.is_empty() => SelectorKey::Confirm,
            // A line feed, which upstream also accepts.
            KeyCode::Char('j') if control && !alt && !self.options.is_empty() => {
                SelectorKey::Confirm
            }
            KeyCode::Esc => SelectorKey::Cancel,
            KeyCode::Char('c') if control && !alt => SelectorKey::Cancel,
            _ => SelectorKey::Ignored,
        }
    }

    /// The window of options shown: ten rows centered on the selection and
    /// clamped to the list, as the upstream `updateList`.
    fn visible(&self) -> Range<usize> {
        let count = self.options.len();
        let start = self
            .selected
            .saturating_sub(SELECTOR_ROWS / 2)
            .min(count.saturating_sub(SELECTOR_ROWS));
        start..(start + SELECTOR_ROWS).min(count)
    }

    /// Border, blank, title, blank, options, blank, key hints, blank, border.
    pub(crate) fn render(&self, width: u16) -> Vec<Line<'static>> {
        let width = width.max(1);
        let rule = Line::styled("─".repeat(usize::from(width)), role("border"));
        let accent = role("accent");
        let mut lines = vec![rule.clone(), Line::raw("")];
        lines.extend(text_rows(
            &self.title,
            width,
            accent.add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::raw(""));
        let visible = self.visible();
        for (row, option) in self.options.iter().enumerate() {
            if !visible.contains(&row) {
                continue;
            }
            let spans = if row == self.selected {
                [
                    Span::styled("→ ", accent),
                    Span::styled(option.as_str(), accent),
                ]
            } else {
                [Span::raw("  "), Span::styled(option.as_str(), role("text"))]
            };
            lines.extend(span_rows(&spans, width));
        }
        if visible.start > 0 || visible.end < self.options.len() {
            lines.push(Line::styled(
                format!("  ({}/{})", self.selected + 1, self.options.len()),
                role("muted"),
            ));
        }
        lines.push(Line::raw(""));
        // The upstream `keyHint`: each key in `dim`, its label in `muted`.
        let (dim, muted) = (role("dim"), role("muted"));
        lines.extend(span_rows(
            &[
                Span::styled("↑↓", dim),
                Span::styled(" navigate", muted),
                Span::raw("  "),
                Span::styled(CONFIRM_KEY, dim),
                Span::styled(" select", muted),
                Span::raw("  "),
                Span::styled(CANCEL_KEY, dim),
                Span::styled(" cancel", muted),
            ],
            width,
        ));
        lines.extend([Line::raw(""), rule]);
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| line.to_string().trim_end().to_owned())
            .collect()
    }

    fn missing_directory(fallback: &str) -> Selector {
        Selector::new(
            "Session cwd does not exist: /Users/sam/work/old-project-with-a-long-name",
            vec![
                format!("Continue in {fallback} (asks again next time)"),
                format!("Fork into {fallback} (new session ID, original kept)"),
                "Cancel".into(),
            ],
        )
    }

    fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn the_missing_directory_question_wraps_like_text_components_at_each_width() {
        let selector = missing_directory("/Users/sam/work/quip");
        let rule = |width| "─".repeat(width);
        assert_eq!(
            text(&selector.render(80)),
            [
                rule(80).as_str(),
                "",
                " Session cwd does not exist: /Users/sam/work/old-project-with-a-long-name",
                "",
                " → Continue in /Users/sam/work/quip (asks again next time)",
                "   Fork into /Users/sam/work/quip (new session ID, original kept)",
                "   Cancel",
                "",
                " ↑↓ navigate  enter select  escape/ctrl+c cancel",
                "",
                rule(80).as_str(),
            ]
        );
        // The design's 60-column example: the path moves whole to its own
        // row, and "kept)" continues at the padding column.
        assert_eq!(
            text(&selector.render(60)),
            [
                rule(60).as_str(),
                "",
                " Session cwd does not exist:",
                " /Users/sam/work/old-project-with-a-long-name",
                "",
                " → Continue in /Users/sam/work/quip (asks again next time)",
                "   Fork into /Users/sam/work/quip (new session ID, original",
                " kept)",
                "   Cancel",
                "",
                " ↑↓ navigate  enter select  escape/ctrl+c cancel",
                "",
                rule(60).as_str(),
            ]
        );
        // A token wider than the row is split where it must be.
        assert_eq!(
            text(&selector.render(40)),
            [
                rule(40).as_str(),
                "",
                " Session cwd does not exist:",
                " /Users/sam/work/old-project-with-a-lon",
                " g-name",
                "",
                " → Continue in /Users/sam/work/quip",
                " (asks again next time)",
                "   Fork into /Users/sam/work/quip (new",
                " session ID, original kept)",
                "   Cancel",
                "",
                " ↑↓ navigate  enter select",
                " escape/ctrl+c cancel",
                "",
                rule(40).as_str(),
            ]
        );
    }

    #[test]
    fn rows_use_upstream_roles_for_borders_title_selection_and_hints() {
        let selector = missing_directory("/here");
        let lines = selector.render(80);
        assert_eq!(lines[0].style, role("border"));
        let title = lines[2]
            .spans
            .iter()
            .find(|span| span.content.contains("Session"))
            .unwrap();
        assert_eq!(title.style, role("accent").add_modifier(Modifier::BOLD));
        let selected: Vec<_> = lines[4]
            .spans
            .iter()
            .filter(|span| !span.content.trim().is_empty())
            .collect();
        assert!(selected.iter().all(|span| span.style == role("accent")));
        let other = lines[5]
            .spans
            .iter()
            .find(|span| span.content.contains("Fork"))
            .unwrap();
        assert_eq!(other.style, role("text"));
        // Keys in `dim` and labels in `muted`, which the default palette
        // draws alike, so the wrapper joins them into one span per hint.
        let hint = &lines[8];
        let style = |text: &str| {
            hint.spans
                .iter()
                .find(|span| span.content.contains(text))
                .unwrap()
                .style
        };
        assert_eq!(style("↑↓"), role("dim"));
        assert_eq!(style("navigate"), role("muted"));
        assert_eq!(style("enter"), role("dim"));
        assert_eq!(style("escape/ctrl+c"), role("dim"));
        assert_eq!(style("cancel"), role("muted"));
        let gaps: Vec<_> = hint
            .spans
            .iter()
            .filter(|span| span.content == "  ")
            .collect();
        assert_eq!(gaps.len(), 2);
        assert!(gaps.iter().all(|span| span.style == Default::default()));
    }

    #[test]
    fn twelve_options_show_ten_around_the_selection_with_its_position() {
        let options: Vec<String> = (1..=12).map(|index| format!("Option {index}")).collect();
        let mut selector = Selector::new("Pick one", options);
        let shown = |selector: &Selector| {
            let rows = text(&selector.render(40));
            let options: Vec<String> = rows
                .iter()
                .filter(|row| row.contains("Option"))
                .map(|row| row.trim_start_matches([' ', '→']).to_owned())
                .collect();
            let position = rows
                .iter()
                .find(|row| row.starts_with("  (") && row.ends_with(')'))
                .cloned();
            (options, position)
        };
        let (options, position) = shown(&selector);
        assert_eq!(options.first().unwrap(), "Option 1");
        assert_eq!(options.last().unwrap(), "Option 10");
        assert_eq!(position.as_deref(), Some("  (1/12)"));
        for _ in 0..7 {
            selector.key(press(KeyCode::Down, KeyModifiers::NONE));
        }
        // Centered on the eighth option and clamped to the end of the list.
        let (options, position) = shown(&selector);
        assert_eq!(options.first().unwrap(), "Option 3");
        assert_eq!(options.last().unwrap(), "Option 12");
        assert_eq!(position.as_deref(), Some("  (8/12)"));
        let rows = selector.render(40);
        let scroll = rows.iter().find(|row| row.to_string().contains("(8/12)"));
        assert_eq!(scroll.unwrap().style, role("muted"));
        // Three options need no position line.
        assert_eq!(shown(&missing_directory("/here")).1, None);
    }

    #[test]
    fn keys_move_stop_at_the_ends_confirm_and_cancel_as_upstream_does() {
        let mut selector = missing_directory("/here");
        let none = KeyModifiers::NONE;
        assert_eq!(selector.key(press(KeyCode::Up, none)), SelectorKey::Moved);
        assert_eq!(selector.selected_index(), 0);
        assert_eq!(
            selector.key(press(KeyCode::Char('j'), none)),
            SelectorKey::Moved
        );
        assert_eq!(selector.key(press(KeyCode::Down, none)), SelectorKey::Moved);
        assert_eq!(selector.key(press(KeyCode::Down, none)), SelectorKey::Moved);
        assert_eq!(selector.selected_index(), 2);
        assert_eq!(
            selector.key(press(KeyCode::Char('k'), none)),
            SelectorKey::Moved
        );
        assert_eq!(selector.selected_index(), 1);
        assert_eq!(
            selector.key(press(KeyCode::Enter, none)),
            SelectorKey::Confirm
        );
        assert_eq!(
            selector.key(press(KeyCode::Char('j'), KeyModifiers::CONTROL)),
            SelectorKey::Confirm
        );
        assert_eq!(selector.key(press(KeyCode::Esc, none)), SelectorKey::Cancel);
        assert_eq!(
            selector.key(press(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            SelectorKey::Cancel
        );
        assert_eq!(
            selector.key(press(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            SelectorKey::ToggleTools
        );
        assert_eq!(
            selector.key(press(KeyCode::Char('x'), none)),
            SelectorKey::Ignored
        );
        // Alt+J is not a plain `j`.
        assert_eq!(
            selector.key(press(KeyCode::Char('j'), KeyModifiers::ALT)),
            SelectorKey::Ignored
        );
        assert_eq!(selector.selected_index(), 1);
    }
}
