//! pi-tui's `SelectList` (`components/select-list.js`), shared by the dialogs that copy Pi's
//! menus. Rendering is pure; the caller owns the dock and routes keys here.
//!
//! The in-chat MCP design (section 3.9) owns this file and adds Pi's dialog `Frame` and
//! extension `Selector` beside the list. The theme submenus needed the list first.
//! See ../PI-LICENSE for the upstream MIT notice.

use crate::{palette::role, transcript::safe_text};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    style::Style,
    text::{Line, Span},
};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// pi-tui's default `tui.select.confirm` keys, which the hints show until key handling reads
/// the keymap.
pub(crate) const CONFIRM_KEY: &str = "enter";
/// pi-tui's default `tui.select.cancel` keys.
pub(crate) const CANCEL_KEY: &str = "escape/ctrl+c";
const COLUMN_GAP: usize = 2;
const MIN_DESCRIPTION_WIDTH: usize = 10;

/// Text cut to `width` terminal columns without an ellipsis, as pi-tui's
/// `truncateToWidth(text, width, "")`. A wide character that would cross the edge is dropped.
pub(crate) fn truncate(text: &str, width: usize) -> String {
    let mut cells = 0;
    text.graphemes(true)
        .take_while(|grapheme| {
            cells += grapheme.width();
            cells <= width
        })
        .collect()
}

/// Terminal-safe text with each run of line breaks replaced by a space, so a label stays on
/// its row. Leading spaces stay, as pi-tui shows a label as given.
pub(crate) fn safe_line(text: &str) -> String {
    safe_text(text)
        .split('\n')
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// One row of a [`SelectList`], pi-tui's `SelectItem`. The list shows the label, or the value
/// when the label is empty, and the description after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SelectItem {
    pub(crate) value: String,
    pub(crate) label: String,
    pub(crate) description: String,
    /// The label, or the value when the label is empty, on one safe line.
    shown: String,
}

impl SelectItem {
    /// Labels and descriptions may come from files, such as theme names: what the list shows
    /// of them becomes terminal-safe single lines. The value is kept as given. As in pi-tui,
    /// the description is trimmed and the label is not.
    pub(crate) fn new(
        value: impl Into<String>,
        label: impl AsRef<str>,
        description: impl AsRef<str>,
    ) -> Self {
        let value = value.into();
        let label = safe_line(label.as_ref());
        let shown = if label.is_empty() {
            safe_line(&value)
        } else {
            label.clone()
        };
        Self {
            value,
            label,
            description: safe_line(description.as_ref()).trim().to_owned(),
            shown,
        }
    }

    pub(crate) fn display(&self) -> &str {
        &self.shown
    }
}

/// pi-tui `SelectList` bounds for the primary column, which is as wide as the widest label
/// plus a two-column gap within these bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Columns {
    pub(crate) min: usize,
    pub(crate) max: usize,
}

impl Columns {
    /// The default layout: a fixed 32-column primary column.
    pub(crate) const DEFAULT: Self = Self { min: 32, max: 32 };
    /// `SUBMENU_SELECT_LIST_LAYOUT` of Pi's settings submenus.
    pub(crate) const SUBMENU: Self = Self { min: 12, max: 32 };

    fn fit(self, widest: usize) -> usize {
        widest.max(self.min).min(self.max).max(1)
    }
}

/// A `SelectList` render over any row source: `count` rows, the selection, the window size
/// and the column bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ListView {
    pub(crate) count: usize,
    pub(crate) selected: usize,
    pub(crate) max_visible: usize,
    pub(crate) columns: Columns,
}

impl ListView {
    /// pi-tui's `getVisibleRange`: the window centered on the selection and clamped to the
    /// list.
    pub(crate) fn visible(&self) -> Range<usize> {
        let start = self
            .selected
            .saturating_sub(self.max_visible / 2)
            .min(self.count.saturating_sub(self.max_visible));
        start..(start + self.max_visible).min(self.count)
    }

    /// pi-tui's `SelectList.render`. `item(row)` returns the row's display text and its
    /// description, already on one terminal-safe line; an empty description shows none. The
    /// selected row is drawn in `selected`, other descriptions and the `(i/n)` line in `muted`.
    pub(crate) fn rows<'a>(
        &self,
        width: u16,
        item: impl Fn(usize) -> (&'a str, &'a str),
        selected: Style,
        muted: Style,
    ) -> Vec<Line<'static>> {
        let width = usize::from(width);
        if self.count == 0 {
            return vec![Line::styled(
                truncate("  No matching commands", width),
                muted,
            )];
        }
        let widest = (0..self.count)
            .map(|row| item(row).0.width() + COLUMN_GAP)
            .max()
            .unwrap_or_default();
        let column = self.columns.fit(widest);
        let visible = self.visible();
        let mut lines: Vec<_> = visible
            .clone()
            .map(|row| {
                let (label, description) = item(row);
                list_row(
                    label,
                    description,
                    row == self.selected,
                    width,
                    column,
                    selected,
                    muted,
                )
            })
            .collect();
        if visible.start > 0 || visible.end < self.count {
            let position = format!("  ({}/{})", self.selected + 1, self.count);
            lines.push(Line::styled(
                truncate(&position, width.saturating_sub(2)),
                muted,
            ));
        }
        lines
    }
}

/// pi-tui's `SelectList.renderItem`.
fn list_row(
    label: &str,
    description: &str,
    is_selected: bool,
    width: usize,
    column: usize,
    selected: Style,
    muted: Style,
) -> Line<'static> {
    let prefix = if is_selected { "→ " } else { "  " };
    if !description.is_empty() && width > 40 {
        let column = column.min(width.saturating_sub(prefix.width() + 4)).max(1);
        let value = truncate(label, column.saturating_sub(COLUMN_GAP).max(1));
        let spacing = " ".repeat(column.saturating_sub(value.width()).max(1));
        let start = prefix.width() + value.width() + spacing.len();
        let remaining = width.saturating_sub(start + 2);
        if remaining > MIN_DESCRIPTION_WIDTH {
            let description = truncate(description, remaining);
            return if is_selected {
                Line::styled(format!("{prefix}{value}{spacing}{description}"), selected)
            } else {
                Line::from(vec![
                    Span::raw(format!("{prefix}{value}")),
                    Span::styled(format!("{spacing}{description}"), muted),
                ])
            };
        }
    }
    let value = truncate(label, width.saturating_sub(prefix.width() + 2));
    if is_selected {
        Line::styled(format!("{prefix}{value}"), selected)
    } else {
        Line::raw(format!("{prefix}{value}"))
    }
}

/// What a key did to a [`SelectList`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ListKey {
    /// Not a list key; the caller may use it.
    Ignored,
    /// The selection moved, or stayed at a list end.
    Moved,
    /// Enter on an item: act on [`SelectList::selected_item`].
    Confirm,
    /// Escape or Ctrl+C.
    Cancel,
}

/// pi-tui's `SelectList` with its default keys: Up and Down wrap around, Page Up and Page Down
/// move by the visible count and stop at the ends, Enter confirms, and Escape or Ctrl+C
/// cancels. Any other modifier, Shift included, makes a key no list key, as pi-tui's `up`
/// does not match `shift+up`. The mouse wheel moves one row without wrapping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SelectList {
    items: Vec<SelectItem>,
    selected: usize,
    max_visible: usize,
    columns: Columns,
}

impl SelectList {
    pub(crate) fn new(items: Vec<SelectItem>, max_visible: usize) -> Self {
        Self {
            items,
            selected: 0,
            max_visible,
            columns: Columns::DEFAULT,
        }
    }

    pub(crate) fn with_columns(mut self, columns: Columns) -> Self {
        self.columns = columns;
        self
    }

    pub(crate) fn selected_index(&self) -> usize {
        self.selected
    }

    pub(crate) fn selected_item(&self) -> Option<&SelectItem> {
        self.items.get(self.selected)
    }

    /// Clamped to the list, as pi-tui's `setSelectedIndex`.
    pub(crate) fn set_selected_index(&mut self, index: usize) {
        self.selected = index.min(self.items.len().saturating_sub(1));
    }

    /// Select the item with this value, as Pi's submenus preselect the current value. Returns
    /// false, leaving the selection, when no item has it.
    pub(crate) fn select_value(&mut self, value: &str) -> bool {
        match self.items.iter().position(|item| item.value == value) {
            Some(index) => {
                self.selected = index;
                true
            }
            None => false,
        }
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> ListKey {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let count = self.items.len();
        match key.code {
            KeyCode::Esc => ListKey::Cancel,
            KeyCode::Char('c') if control && !alt => ListKey::Cancel,
            _ if !key.modifiers.is_empty() => ListKey::Ignored,
            KeyCode::Up | KeyCode::Down if count == 0 => ListKey::Moved,
            KeyCode::Up => {
                self.selected = self.selected.checked_sub(1).unwrap_or(count - 1);
                ListKey::Moved
            }
            KeyCode::Down => {
                self.selected = (self.selected + 1) % count;
                ListKey::Moved
            }
            KeyCode::PageUp => {
                self.selected = self.selected.saturating_sub(self.max_visible);
                ListKey::Moved
            }
            KeyCode::PageDown => {
                self.selected = (self.selected + self.max_visible).min(count.saturating_sub(1));
                ListKey::Moved
            }
            KeyCode::Enter if count > 0 => ListKey::Confirm,
            _ => ListKey::Ignored,
        }
    }

    /// One wheel step. Returns whether the selection changed.
    pub(crate) fn wheel(&mut self, down: bool) -> bool {
        let previous = self.selected;
        self.selected = if down {
            (self.selected + 1).min(self.items.len().saturating_sub(1))
        } else {
            self.selected.saturating_sub(1)
        };
        self.selected != previous
    }

    /// The list in at most `rows` lines, the `(i/n)` line included, but always with at least
    /// one item. Returns the lines and the items they show.
    pub(crate) fn render_within(
        &self,
        width: u16,
        rows: usize,
    ) -> (Vec<Line<'static>>, Range<usize>) {
        let count = self.items.len();
        let mut visible = self.max_visible.min(count);
        if visible + usize::from(visible < count) > rows {
            visible = rows.saturating_sub(1).max(1);
        }
        let view = self.view(visible);
        let lines = view.rows(
            width,
            |row| {
                let item = &self.items[row];
                (item.display(), item.description.as_str())
            },
            role("accent"),
            role("muted"),
        );
        (lines, view.visible())
    }

    fn view(&self, max_visible: usize) -> ListView {
        ListView {
            count: self.items.len(),
            selected: self.selected,
            max_visible,
            columns: self.columns,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::{ActiveStyles, Reports, with_styles};

    fn texts(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(ToString::to_string).collect()
    }

    fn items(count: usize) -> Vec<SelectItem> {
        (0..count)
            .map(|index| SelectItem::new(format!("item{index}"), "", ""))
            .collect()
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn rows_follow_pi_s_columns_descriptions_and_position_line() {
        let list = SelectList::new(
            vec![
                SelectItem::new(
                    "system",
                    "✓ system",
                    "Theme created\nfrom your terminal's colors",
                ),
                SelectItem::new("/", "  automatic", "  Use separate themes  "),
                SelectItem::new("dark", "  dark", ""),
            ],
            3,
        )
        .with_columns(Columns::SUBMENU);
        let (lines, shown) = list.render_within(60, 10);
        assert_eq!(shown, 0..3);
        assert_eq!(
            texts(&lines),
            [
                "→ ✓ system     Theme created from your terminal's colors",
                "    automatic  Use separate themes",
                "    dark",
            ]
        );
        // At 40 columns or fewer, descriptions are dropped.
        assert_eq!(texts(&list.render_within(40, 10).0)[0], "→ ✓ system");
        // A narrow list keeps one item and the position line.
        let (lines, shown) = list.render_within(60, 1);
        assert_eq!(shown, 0..1);
        assert_eq!(texts(&lines)[1], "  (1/3)");
    }

    #[test]
    fn the_selected_row_is_accent_and_other_descriptions_muted() {
        let list = SelectList::new(
            vec![
                SelectItem::new("a", "", "first description"),
                SelectItem::new("b", "", "second description"),
            ],
            2,
        );
        let styles = ActiveStyles::system(&Reports::default(), true);
        with_styles(styles, || {
            let lines = list.render_within(80, 5).0;
            assert_eq!(lines[0].style, role("accent"));
            assert_eq!(lines[1].spans[0].style, Style::default());
            assert_eq!(lines[1].spans[1].style, role("muted"));
        });
    }

    #[test]
    fn keys_wrap_page_and_the_wheel_stops_at_the_ends() {
        let mut list = SelectList::new(items(12), 10);
        assert_eq!(list.key(press(KeyCode::Up)), ListKey::Moved);
        assert_eq!(list.selected_index(), 11);
        assert_eq!(list.key(press(KeyCode::Down)), ListKey::Moved);
        assert_eq!(list.selected_index(), 0);
        list.key(press(KeyCode::PageDown));
        assert_eq!(list.selected_index(), 10);
        list.key(press(KeyCode::PageDown));
        assert_eq!(list.selected_index(), 11);
        list.key(press(KeyCode::PageUp));
        assert_eq!(list.selected_index(), 1);
        assert_eq!(list.render_within(80, 20).1, 0..10);
        assert!(list.wheel(true));
        assert_eq!(list.selected_index(), 2);
        list.set_selected_index(11);
        assert_eq!(list.render_within(80, 20).1, 2..12);
        assert!(!list.wheel(true));
        list.set_selected_index(0);
        assert!(!list.wheel(false));
        assert_eq!(list.key(press(KeyCode::Enter)), ListKey::Confirm);
        assert_eq!(list.key(press(KeyCode::Esc)), ListKey::Cancel);
        assert_eq!(
            list.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            ListKey::Cancel
        );
        // Pi's lists take no j/k, and a modified arrow is another key.
        for key in [
            press(KeyCode::Char('j')),
            press(KeyCode::Char('k')),
            press(KeyCode::Char(' ')),
            KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT),
        ] {
            assert_eq!(list.key(key), ListKey::Ignored, "{key:?}");
        }
        assert_eq!(list.selected_index(), 0);
        assert!(list.select_value("item7"));
        assert!(!list.select_value("absent"));
        assert_eq!(list.selected_item().unwrap().value, "item7");
    }

    #[test]
    fn labels_lose_escape_sequences_and_line_breaks() {
        let item = SelectItem::new("evil\u{1b}]0;title\u{7}", "", "one\ntwo");
        assert_eq!(item.display(), "evil");
        assert_eq!(item.description, "one two");
        assert_eq!(item.value, "evil\u{1b}]0;title\u{7}");
    }
}
