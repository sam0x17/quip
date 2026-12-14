//! Dialog widgets after the reference agent 1.8.0's: the MCP manager's framed
//! menu (`extensions/mcp/ui.js`), the reference TUI's `SelectList`, and the
//! extension `Selector` (`modes/interactive/components/extension-selector.js`),
//! which also asks Quip's own questions: `/import`'s confirmation, the missing
//! working directory choice, `/mcp reconnect`'s server choice and the project
//! trust question, and handles the `/trust` dialog's keys. Rendering is
//! pure; the caller owns the dock and routes keys here. The upstream MIT
//! notice is the license file in this crate's `src` directory.

use crate::{
    keymap::{Action::*, Keymap, order},
    palette::role,
    transcript::{safe_text, span_rows, text_rows},
};
#[cfg(test)]
use crossterm::event::KeyModifiers;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[cfg(test)]
mod tests;

/// A framed menu shows at most this many rows before it scrolls (`ui.js` `MAX_VISIBLE_ITEMS`).
pub(crate) const MENU_ROWS: usize = 12;
/// The extension selector's visible rows.
const SELECTOR_ROWS: usize = 10;
const COLUMN_GAP: usize = 2;
const MIN_DESCRIPTION_WIDTH: usize = 10;

/// The reference agent's `keyHint`: the key in `dim`, then a space and the
/// label in `muted`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hint {
    pub(crate) key: String,
    pub(crate) label: String,
}

impl Hint {
    pub(crate) fn new(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
        }
    }
}

/// Hints joined by `separator`. The reference agent wraps the hints of a frame
/// footer in `dim`, but each hint resets the foreground, so separators keep the
/// default color.
pub(super) fn hint_spans(hints: &[Hint], separator: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (index, hint) in hints.iter().filter(|hint| !hint.key.is_empty()).enumerate() {
        if index > 0 {
            spans.push(Span::raw(separator.to_owned()));
        }
        spans.push(Span::styled(hint.key.clone(), role("dim")));
        spans.push(Span::styled(format!(" {}", hint.label), role("muted")));
    }
    spans
}

/// A single muted line for the model and permission panels.
pub(super) fn compact_selector_hint(keys: &Keymap, prefix: &str, confirm: &str) -> String {
    let mut parts = Vec::new();
    if !prefix.is_empty() {
        parts.push(prefix.to_owned());
    }
    for (key, label) in [
        (keys.navigation().as_str(), "navigate"),
        (keys.text(TuiSelectConfirm), confirm),
        (keys.compact_cancel("escape"), "cancel"),
    ] {
        if !key.is_empty() {
            parts.push(format!("{key} {label}"));
        }
    }
    format!(" {}", parts.join(" · "))
}

pub(super) fn selector_hints(keys: &Keymap, confirm: &str) -> Vec<Span<'static>> {
    hint_spans(
        &[
            Hint::new(keys.navigation(), "navigate"),
            Hint::new(keys.text(TuiSelectConfirm), confirm),
            Hint::new(keys.text(TuiSelectCancel), "cancel"),
        ],
        "  ",
    )
}

/// Text cut to `width` terminal columns without an ellipsis, as the reference
/// TUI's `truncateToWidth(text, width, "")`. A wide character that would cross
/// the edge is dropped.
pub(crate) fn truncate(text: &str, width: usize) -> String {
    let mut cells = 0;
    text.graphemes(true)
        .take_while(|grapheme| {
            cells += grapheme.width();
            cells <= width
        })
        .collect()
}

/// Terminal-safe text on one line: the reference TUI's `normalizeToSingleLine`,
/// which joins lines with a space and trims the result.
fn single_line(text: &str) -> String {
    joined_lines(text).trim().to_owned()
}

/// Terminal-safe text with each run of line breaks replaced by a space. The
/// reference TUI shows a label as given, leading spaces included; Quip keeps it
/// on its row.
pub(crate) fn joined_lines(text: &str) -> String {
    safe_text(text)
        .split('\n')
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// One row of a [`SelectList`], the reference TUI's `SelectItem`. The list
/// shows the label, or the value when the label is empty, and the description
/// after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SelectItem {
    pub(crate) value: String,
    pub(crate) label: String,
    pub(crate) description: String,
    /// The label, or the value when the label is empty, on one safe line.
    shown: String,
}

impl SelectItem {
    /// Value, label and description may be untrusted, such as names and tool
    /// descriptions from an MCP server: what the list shows of them becomes
    /// terminal-safe single lines. The value itself is kept as given. As in
    /// the reference TUI, a label keeps its leading and trailing spaces and
    /// only the description is trimmed.
    pub(crate) fn new(
        value: impl Into<String>,
        label: impl AsRef<str>,
        description: impl AsRef<str>,
    ) -> Self {
        let value = value.into();
        let label = joined_lines(label.as_ref());
        let shown = if label.is_empty() {
            joined_lines(&value)
        } else {
            label.clone()
        };
        Self {
            value,
            label,
            description: single_line(description.as_ref()),
            shown,
        }
    }

    pub(crate) fn display(&self) -> &str {
        &self.shown
    }
}

/// The reference TUI `SelectList` bounds for the primary column, which is as
/// wide as the widest label plus a two-column gap within these bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Columns {
    pub(crate) min: usize,
    pub(crate) max: usize,
}

impl Columns {
    /// The default layout: a fixed 32-column primary column.
    pub(crate) const DEFAULT: Self = Self { min: 32, max: 32 };
    /// The editor's `SLASH_COMMAND_SELECT_LIST_LAYOUT`, used when the
    /// completion prefix starts with `/`, and the theme submenus' layout.
    pub(crate) const SLASH: Self = Self { min: 12, max: 32 };

    fn fit(self, widest: usize) -> usize {
        widest.max(self.min).min(self.max).max(1)
    }
}

/// A `SelectList` render over any row source: `count` rows, the selection,
/// the window size and the column bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ListView {
    pub(crate) count: usize,
    pub(crate) selected: usize,
    pub(crate) max_visible: usize,
    pub(crate) columns: Columns,
}

impl ListView {
    /// The reference TUI's `getVisibleRange`: the window centered on the
    /// selection and clamped to the list.
    pub(crate) fn visible(&self) -> Range<usize> {
        let start = self
            .selected
            .saturating_sub(self.max_visible / 2)
            .min(self.count.saturating_sub(self.max_visible));
        start..(start + self.max_visible).min(self.count)
    }

    /// The reference TUI's `SelectList.render`. `item(row)` returns the row's
    /// display text and its description, already on one terminal-safe line; an
    /// empty description shows none. The selected row is drawn in `selected`,
    /// other descriptions and the `(i/n)` line in `muted`.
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

/// The reference TUI's `SelectList.renderItem`.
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

/// The reference TUI's `SelectList` with its keys: Up and Down wrap around,
/// Page Up and Page Down move by the visible count and stop at the ends, and
/// the mouse wheel moves one row without wrapping. The reference agent's row
/// clicks (a press selects the row, a click confirms it) are not handled yet;
/// the first dialog that takes clicks adds them here.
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

    /// A framed menu's list, which shows up to [`MENU_ROWS`] rows.
    pub(crate) fn menu(items: Vec<SelectItem>) -> Self {
        let rows = items.len().min(MENU_ROWS);
        Self::new(items, rows)
    }

    pub(crate) fn with_columns(mut self, columns: Columns) -> Self {
        self.columns = columns;
        self
    }

    pub(crate) fn items(&self) -> &[SelectItem] {
        &self.items
    }

    pub(crate) fn selected_index(&self) -> usize {
        self.selected
    }

    pub(crate) fn selected_item(&self) -> Option<&SelectItem> {
        self.items.get(self.selected)
    }

    /// Clamped to the list, as the reference TUI's `setSelectedIndex`.
    pub(crate) fn set_selected_index(&mut self, index: usize) {
        self.selected = index.min(self.items.len().saturating_sub(1));
    }

    /// Select the item with this value, as the reference agent's menus keep
    /// their selection across rebuilds. Returns false, leaving the selection,
    /// when no item has it.
    pub(crate) fn select_value(&mut self, value: &str) -> bool {
        match self.items.iter().position(|item| item.value == value) {
            Some(index) => {
                self.selected = index;
                true
            }
            None => false,
        }
    }

    fn view(&self, max_visible: usize) -> ListView {
        ListView {
            count: self.items.len(),
            selected: self.selected,
            max_visible,
            columns: self.columns,
        }
    }

    #[cfg(test)]
    pub(crate) fn key(&mut self, key: KeyEvent) -> ListKey {
        self.key_with(key, &Keymap::defaults(Default::default()))
    }

    pub(crate) fn key_with(&mut self, key: KeyEvent, keymap: &Keymap) -> ListKey {
        let count = self.items.len();
        match keymap.first_match(order::SELECT, &key) {
            Some(TuiSelectCancel) => ListKey::Cancel,
            Some(TuiSelectUp | TuiSelectDown) if count == 0 => ListKey::Moved,
            Some(TuiSelectUp) => {
                self.selected = self.selected.checked_sub(1).unwrap_or(count - 1);
                ListKey::Moved
            }
            Some(TuiSelectDown) => {
                self.selected = (self.selected + 1) % count;
                ListKey::Moved
            }
            Some(TuiSelectPageUp) => {
                self.selected = self.selected.saturating_sub(self.max_visible);
                ListKey::Moved
            }
            Some(TuiSelectPageDown) => {
                self.selected = (self.selected + self.max_visible).min(count.saturating_sub(1));
                ListKey::Moved
            }
            Some(TuiSelectConfirm) if count > 0 => ListKey::Confirm,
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

    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "kept for the dialogs that reuse these widgets, such as the theme and trust prompts"
        )
    )]
    pub(crate) fn render(&self, width: u16) -> Vec<Line<'static>> {
        self.render_rows(width, self.max_visible)
    }

    fn render_rows(&self, width: u16, max_visible: usize) -> Vec<Line<'static>> {
        self.view(max_visible).rows(
            width,
            |row| {
                let item = &self.items[row];
                (item.display(), item.description.as_str())
            },
            role("accent"),
            role("muted"),
        )
    }

    /// The rows of the list in at most `rows` lines, the `(i/n)` line
    /// included, but always at least one item. Returns the lines and the
    /// items they show, which a click's row maps to.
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
        (
            self.render_rows(width, visible),
            self.view(visible).visible(),
        )
    }
}

/// The part of a [`Frame`] between its header and its footer.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Body<'a> {
    /// The reference agent's first manager screen: muted `Loading…` with a
    /// blank row after it.
    Loading,
    /// Muted text, as a menu's empty text and a status screen's message.
    Text(&'a str),
    /// A list, which shrinks to fit [`Frame::render_within`].
    List(&'a SelectList),
}

/// The reference agent's `frame()` from the MCP manager: an `accent` rule, the
/// `accent` bold title, muted details and the `error` line, a blank row, the
/// body, then a blank row and the key hints when there are any, and a closing
/// rule. Text wraps at word boundaries with one column of padding.
#[derive(Clone, Debug)]
pub(crate) struct Frame<'a> {
    pub(crate) title: String,
    pub(crate) details: Vec<String>,
    pub(crate) error: Option<String>,
    pub(crate) body: Body<'a>,
    pub(crate) footer: Vec<Hint>,
}

impl<'a> Frame<'a> {
    pub(crate) fn new(title: impl Into<String>, body: Body<'a>) -> Self {
        Self {
            title: title.into(),
            details: Vec::new(),
            error: None,
            body,
            footer: Vec::new(),
        }
    }

    /// The manager's first screen, before any state arrives.
    pub(crate) fn loading(title: impl Into<String>) -> Self {
        Self::new(title, Body::Loading)
    }

    /// The reference agent's `menu()`: the list with `confirm` and `cancel`
    /// hints, or with no items the muted `empty` text and only the `cancel`
    /// hint.
    pub(crate) fn menu(
        title: impl Into<String>,
        list: &'a SelectList,
        empty: &'a str,
        confirm: &str,
        cancel: &str,
        keys: &Keymap,
    ) -> Self {
        if list.items().is_empty() {
            Self {
                footer: vec![Hint::new(keys.text(TuiSelectCancel), cancel)],
                ..Self::new(title, Body::Text(empty))
            }
        } else {
            Self {
                footer: vec![
                    Hint::new(keys.text(TuiSelectConfirm), confirm),
                    Hint::new(keys.text(TuiSelectCancel), cancel),
                ],
                ..Self::new(title, Body::List(list))
            }
        }
    }

    pub(crate) fn with_details(mut self, details: Vec<String>) -> Self {
        self.details = details;
        self
    }

    pub(crate) fn with_error(mut self, error: Option<String>) -> Self {
        self.error = error;
        self
    }

    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "kept for the dialogs that reuse these widgets, such as the theme and trust prompts"
        )
    )]
    pub(crate) fn render(&self, width: u16) -> Vec<Line<'static>> {
        self.render_within(width, usize::MAX)
    }

    /// Render in at most `rows` lines by showing fewer list rows (never
    /// fewer than one). Other parts keep their full height.
    pub(crate) fn render_within(&self, width: u16, rows: usize) -> Vec<Line<'static>> {
        let width = width.max(1);
        let accent = role("accent");
        let rule = Line::styled("─".repeat(usize::from(width)), accent);
        let text = |text: &str, style| {
            if text.trim().is_empty() {
                Vec::new()
            } else {
                text_rows(text, width, style)
            }
        };
        let mut lines = vec![rule.clone()];
        lines.extend(text(&self.title, accent.add_modifier(Modifier::BOLD)));
        lines.extend(text(&self.details.join("\n"), role("muted")));
        lines.extend(text(
            self.error.as_deref().unwrap_or_default(),
            role("error"),
        ));
        lines.push(Line::raw(""));
        let mut footer = Vec::new();
        if !self.footer.is_empty() {
            footer.push(Line::raw(""));
            footer.extend(span_rows(&hint_spans(&self.footer, " • "), width));
        }
        footer.push(rule);
        match self.body {
            Body::Loading => {
                lines.extend(text("Loading…", role("muted")));
                lines.push(Line::raw(""));
            }
            Body::Text(body) => lines.extend(text(body, role("muted"))),
            Body::List(list) => {
                let room = rows.saturating_sub(lines.len() + footer.len());
                lines.extend(list.render_within(width, room).0);
            }
        }
        lines.extend(footer);
        lines
    }
}

/// What a key did to a [`Selector`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectorKey {
    Ignored,
    Moved,
    /// Enter or Ctrl+J: act on [`Selector::selected_option`].
    Confirm,
    /// Escape or Ctrl+C.
    Cancel,
    /// Ctrl+O, which the reference agent passes on to expand or collapse tool
    /// output.
    ToggleTools,
}

/// The reference agent's extension selector, used for questions such as `/mcp
/// reconnect`'s server choice: a `border` rule, the `accent` bold title, an
/// optional description in `text`, up to ten options with `→ ` in `accent`
/// before the selected one, the navigation hints and a closing rule. Up/`k` and
/// Down/`j` stop at the ends. Long titles and options wrap as the reference
/// TUI's `Text` wraps them, at word boundaries with one column of padding,
/// continuing at the padding column; a line break in the title starts a new
/// row.
///
/// mcp-reload §3.9 specifies this selector with "no wrap", but the reference
/// agent 1.8.0 wraps both, as `.local/verification/env-missing-cwd-*.py`
/// show at 50 columns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Selector {
    title: String,
    description: String,
    options: Vec<String>,
    selected: usize,
}

impl Selector {
    pub(crate) fn new(title: impl Into<String>, options: Vec<String>) -> Self {
        Self {
            title: title.into(),
            description: String::new(),
            options,
            selected: 0,
        }
    }

    /// The reference agent's `opts.description`: a blank row and this text,
    /// wrapped, between the title and the options. An empty description shows
    /// nothing.
    pub(crate) fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// Starts on the option at `index`, clamped to the options.
    pub(crate) fn with_selected(mut self, index: usize) -> Self {
        self.selected = index.min(self.options.len().saturating_sub(1));
        self
    }

    pub(crate) fn selected_index(&self) -> usize {
        self.selected
    }

    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "kept for the questions that reuse the selector, such as the trust prompt"
        )
    )]
    pub(crate) fn selected_option(&self) -> Option<&str> {
        self.options.get(self.selected).map(String::as_str)
    }

    #[cfg(test)]
    pub(crate) fn key(&mut self, key: KeyEvent) -> SelectorKey {
        self.key_with(key, &Keymap::defaults(Default::default()))
    }

    pub(crate) fn key_with(&mut self, key: KeyEvent, keymap: &Keymap) -> SelectorKey {
        let plain = key.modifiers.is_empty();
        let action = keymap
            .first_match(order::SELECT, &key)
            .or_else(|| match key.code {
                _ if keymap.matches(AppToolsExpand, &key) => Some(AppToolsExpand),
                KeyCode::Char('k') if plain => Some(TuiSelectUp),
                KeyCode::Char('j') if plain => Some(TuiSelectDown),
                _ => None,
            });
        match action {
            Some(AppToolsExpand) => SelectorKey::ToggleTools,
            Some(TuiSelectUp | TuiSelectPageUp) => {
                let step = if action == Some(TuiSelectUp) {
                    1
                } else {
                    SELECTOR_ROWS
                };
                self.selected = self.selected.saturating_sub(step);
                SelectorKey::Moved
            }
            Some(TuiSelectDown | TuiSelectPageDown) => {
                let step = if action == Some(TuiSelectDown) {
                    1
                } else {
                    SELECTOR_ROWS
                };
                self.selected = (self.selected + step).min(self.options.len().saturating_sub(1));
                SelectorKey::Moved
            }
            Some(TuiSelectConfirm) if !self.options.is_empty() => SelectorKey::Confirm,
            Some(TuiSelectCancel) => SelectorKey::Cancel,
            _ => SelectorKey::Ignored,
        }
    }

    #[cfg(test)]
    pub(crate) fn render(&self, width: u16) -> Vec<Line<'static>> {
        self.render_with(width, &Keymap::defaults(Default::default()))
    }

    pub(crate) fn render_with(&self, width: u16, keymap: &Keymap) -> Vec<Line<'static>> {
        let width = width.max(1);
        let rule = Line::styled("─".repeat(usize::from(width)), role("border"));
        let accent = role("accent");
        let mut lines = vec![rule.clone(), Line::raw("")];
        lines.extend(text_rows(
            &self.title,
            width,
            accent.add_modifier(Modifier::BOLD),
        ));
        if !self.description.is_empty() {
            lines.push(Line::raw(""));
            lines.extend(text_rows(&self.description, width, role("text")));
        }
        lines.push(Line::raw(""));
        let view = ListView {
            count: self.options.len(),
            selected: self.selected,
            max_visible: SELECTOR_ROWS,
            columns: Columns::DEFAULT,
        };
        let visible = view.visible();
        for (row, option) in self.options.iter().enumerate().skip(visible.start) {
            if row == visible.end {
                break;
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
        let hints = selector_hints(keymap, "select");
        lines.extend(span_rows(&hints, width));
        lines.extend([Line::raw(""), rule]);
        lines
    }
}
