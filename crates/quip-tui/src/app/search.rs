//! Upstream 1.8.0 fullscreen transcript search (`tui.altScreen.search`).
//!
//! The panel floats over the top-right corner of the transcript with its own
//! single-line input, so the chat draft stays untouched. Matching, selection,
//! scrolling and the panel layout follow the upstream `alt-screen-search.js` and
//! `tui-alt-screen.js`.

mod index;

use super::scroll::Scroll;
use crate::{
    app::render::truncate,
    editor::Editor,
    keymap::{
        Action,
        Action::{TuiAltScreenSearchNext, TuiAltScreenSearchPrevious},
        Keymap,
    },
    palette::role,
};
use crossterm::event::{KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use index::{Index, Key};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::{ops::Range, time::Duration};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const PLACEHOLDER: &str = "Find in transcript";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Direction {
    Previous,
    Next,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// The query changed: select the first match at or below the anchor row.
    Query,
    Next,
    Previous,
    /// Keep the selection, by key when the rendered rows change.
    Retain,
}

/// The footer's navigation labels, relative to the panel until drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Buttons {
    row: u16,
    previous: Range<u16>,
    next: Range<u16>,
}

pub(super) struct Search {
    input: Editor,
    query: String,
    index: Index,
    indexed_at: Option<Duration>,
    pending: bool,
    selected: Option<usize>,
    key: Option<Key>,
    mode: Mode,
    /// The previous selection's first row when the query last changed; the
    /// viewport's top row when nothing was selected.
    anchor: Option<usize>,
    hover: Option<Direction>,
    covered: Vec<Rect>,
    buttons: Option<Buttons>,
    previous_label: String,
    next_label: String,
}

#[cfg(any(test, feature = "bench"))]
impl Default for Search {
    fn default() -> Self {
        Self::new(&Keymap::defaults(crate::keymap::Platform::default()))
    }
}

impl Search {
    pub(super) fn input_editor(&self) -> &Editor {
        &self.input
    }

    pub(super) fn new(keymap: &Keymap) -> Self {
        let mut search = Self {
            input: Editor::new(),
            query: String::new(),
            index: Index::default(),
            indexed_at: None,
            pending: false,
            selected: None,
            key: None,
            mode: Mode::Retain,
            anchor: None,
            hover: None,
            covered: Vec::new(),
            buttons: None,
            previous_label: String::new(),
            next_label: String::new(),
        };
        search.set_labels(keymap);
        search
    }

    pub(super) fn set_labels(&mut self, keymap: &Keymap) {
        // The compact search buttons name only the first binding.
        let label = |arrow: &str, action| match keymap.keys(action).first() {
            None => arrow.to_owned(),
            Some(key) => format!(
                "{arrow} {}",
                crate::keymap::key::format_key_text(key.raw(), keymap.platform().darwin, true)
            ),
        };
        self.previous_label = label("↑", TuiAltScreenSearchPrevious);
        self.next_label = label("↓", TuiAltScreenSearchNext);
    }

    /// Edit the query with the upstream single-line input bindings.
    pub fn key(&mut self, key: KeyEvent, action: Option<Action>) {
        let before = self.input.text().to_owned();
        super::input::edit_field(&mut self.input, key, action);
        if self.input.text() != before {
            self.query_changed();
        }
    }

    /// Upstream keeps a pasted query on one line and expands tabs to four spaces.
    pub fn paste(&mut self, text: &str) {
        let text = text.replace(['\r', '\n'], "").replace('\t', "    ");
        let before = self.input.text().len();
        if self.input.insert(&text).is_ok() && self.input.text().len() != before {
            self.query_changed();
        }
    }

    pub fn navigate(&mut self, direction: Direction) {
        if self.input.text().is_empty() {
            return;
        }
        self.mode = match direction {
            Direction::Previous => Mode::Previous,
            Direction::Next => Mode::Next,
        };
    }

    fn query_changed(&mut self) {
        self.anchor = self
            .selected
            .and_then(|index| self.index.matches().get(index))
            .map(|found| found.first().row);
        self.mode = Mode::Query;
    }

    /// Key frames can get ahead of the update throttle. Coalesce their
    /// incoming document changes too, except when the user just edited
    /// the query or asked for a match. A pending refresh schedules a
    /// trailing frame even if no more network updates arrive.
    pub(super) fn refresh_document(
        &mut self,
        document: &super::render::DocumentView,
        generation: u64,
        scroll: &mut Scroll,
        now: Duration,
    ) -> bool {
        self.pending = false;
        let changed = self.index.generation != Some(generation);
        if self.mode == Mode::Retain {
            if !changed || self.input.text().trim().is_empty() {
                return false;
            }
            if self
                .indexed_at
                .is_some_and(|last| now.saturating_sub(last) < super::schedule::THROTTLE)
            {
                self.pending = true;
                return false;
            }
        }
        if changed && !self.input.text().trim().is_empty() {
            self.indexed_at = Some(now);
        }
        self.refresh_with(scroll, |index, query| {
            index.search_document(document, generation, query)
        })
    }

    /// Schedule one more frame. A zero-sized terminal can skip drawing it
    /// and will refresh the document on the next resize.
    pub(super) fn take_pending(&mut self) -> bool {
        std::mem::take(&mut self.pending)
    }

    #[cfg(any(test, feature = "bench"))]
    pub fn refresh(&mut self, lines: &[Line<'_>], scroll: &mut Scroll) -> bool {
        self.refresh_with(scroll, |index, query| index.search(lines, query))
    }

    /// Match the rendered transcript rows and settle the selection. Returns
    /// whether the viewport moved to reveal the selected match.
    fn refresh_with(
        &mut self,
        scroll: &mut Scroll,
        search: impl FnOnce(&mut Index, &str) -> bool,
    ) -> bool {
        if self.query != self.input.text() {
            self.query.clear();
            self.query.push_str(self.input.text());
        }
        if self.query.trim().is_empty() {
            self.index.forget();
            self.selected = None;
            self.key = None;
            self.mode = Mode::Retain;
            self.anchor = None;
            return false;
        }
        let reveal = self.mode != Mode::Retain;
        let changed = search(&mut self.index, &self.query);
        if !changed && !reveal {
            return false;
        }
        let matches = self.index.matches();
        let count = matches.len();
        let exact = if changed {
            self.key
                .and_then(|key| matches.iter().position(|found| found.key() == key))
        } else {
            self.selected
        };
        let base = exact.or(self
            .selected
            .map(|index| index.min(count.saturating_sub(1))));
        let selected = (count > 0).then(|| match self.mode {
            Mode::Query => {
                let anchor = self.anchor.unwrap_or(scroll.top());
                let first = matches.partition_point(|found| found.first().row < anchor);
                if first < count { first } else { 0 }
            }
            Mode::Next => base.map_or(0, |index| (index + 1) % count),
            Mode::Previous => base.map_or(count - 1, |index| (index + count - 1) % count),
            Mode::Retain => base.unwrap_or(0),
        });
        self.selected = selected;
        self.key = selected.map(|index| matches[index].key());
        self.mode = Mode::Retain;
        self.anchor = None;
        let height = scroll.height();
        let Some(selected) = selected.filter(|_| reveal && height > 0) else {
            return false;
        };
        let (first, last) = (matches[selected].first(), matches[selected].last());
        let before = scroll.top();
        let target = if first.row < before || last.row > before + height - 1 {
            first.row.saturating_sub(height / 3)
        } else {
            before
        };
        // Like upstream, every reveal stops following output, even when the match
        // is already on screen; on the last page that holds the view still.
        scroll.scroll_to(target, true);
        scroll.top() != before
    }

    /// The result label: empty, `No matches`, or `selected/count`.
    fn result(&self) -> String {
        let count = self.index.matches().len();
        if self.pending || self.input.text().is_empty() {
            String::new()
        } else if count == 0 || self.selected.is_none() {
            "No matches".into()
        } else {
            format!("{}/{count}", self.selected.map_or(0, |index| index + 1))
        }
    }

    /// Three panel rows at `width` and the navigation labels.
    fn render(&self, width: u16) -> (Vec<Line<'static>>, Option<Buttons>) {
        let width = usize::from(width.max(1));
        if width == 1 {
            return (vec![Line::raw("┌"), Line::raw("│"), Line::raw("└")], None);
        }
        let inner = width - 2;
        let dim = Style::new().add_modifier(Modifier::DIM);

        let result = truncate(&self.result(), inner.saturating_sub(3), "");
        let result = if result.is_empty() {
            String::new()
        } else {
            format!(" {result} ")
        };
        let input_width = inner - result.width();
        let mut content = clip_spans(
            input_spans(self.input.text(), self.input.cursor(), input_width.max(1)),
            input_width,
        );
        let occupied: usize = content.iter().map(Span::width).sum();
        content.push(Span::raw(" ".repeat(input_width.saturating_sub(occupied))));
        if !result.is_empty() {
            content.push(Span::styled(result, dim));
        }
        let mut input_row = vec![Span::raw("│")];
        input_row.extend(content);
        input_row.push(Span::raw("│"));

        let (mut previous, mut next, mut separator) = (
            self.previous_label.as_str(),
            self.next_label.as_str(),
            " · ",
        );
        let available = inner.saturating_sub(3);
        let mut controls = previous.width() + separator.width() + next.width();
        if controls > available {
            (previous, next, separator) = ("↑", "↓", " ");
            controls = previous.width() + separator.width() + next.width();
        }
        let show = controls <= available;
        let gaps = if show { 2 } else { 0 };
        let right_rule = usize::from(show && inner > controls + gaps);
        let left_rule = inner.saturating_sub(if show { controls } else { 0 } + gaps + right_rule);
        let mut footer = vec![Span::raw(format!("└{}", "─".repeat(left_rule)))];
        let mut buttons = None;
        if show {
            let label = |text: &str, hovered: bool| {
                let text = text.to_owned();
                if hovered {
                    Span::styled(text, Style::new().add_modifier(Modifier::UNDERLINED))
                } else {
                    Span::raw(text)
                }
            };
            footer.push(Span::raw(" "));
            footer.push(label(previous, self.hover == Some(Direction::Previous)));
            footer.push(Span::raw(separator));
            footer.push(label(next, self.hover == Some(Direction::Next)));
            footer.push(Span::raw(" "));
            let previous_start = 1 + left_rule + 1;
            let previous_end = previous_start + previous.width();
            let next_start = previous_end + separator.width();
            let next_end = next_start + next.width();
            let columns = |range: Range<usize>| range.start as u16..range.end as u16;
            buttons = Some(Buttons {
                row: 2,
                previous: columns(previous_start..previous_end),
                next: columns(next_start..next_end),
            });
        }
        footer.push(Span::raw(format!("{}┘", "─".repeat(right_rule))));
        (
            vec![
                Line::raw(format!("┌{}┐", "─".repeat(inner))),
                Line::from(input_row),
                Line::from(footer),
            ],
            buttons,
        )
    }

    /// Draw the panel over everything else, as upstream composites overlays last.
    pub fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        self.buttons = None;
        self.covered.clear();
        let Some(rect) = overlay_rect(area) else {
            return;
        };
        let (lines, buttons) = self.render(rect.width);
        let buffer = frame.buffer_mut();
        for (row, line) in lines.into_iter().enumerate() {
            let y = rect.y + row as u16;
            if y >= area.bottom() {
                break;
            }
            // A wide grapheme straddling the left edge would otherwise hide the border.
            let mut start = rect.x;
            if start > area.x && buffer[(start - 1, y)].symbol().width() > 1 {
                start -= 1;
                buffer[(start, y)].set_symbol(" ");
            }
            self.covered
                .push(Rect::new(start, y, rect.right() - start, 1));
            for x in rect.x..rect.right() {
                buffer[(x, y)].reset();
            }
            buffer.set_line(rect.x, y, &line, rect.width);
        }
        self.buttons = buttons
            .filter(|buttons| rect.y + buttons.row < area.bottom())
            .map(|buttons| Buttons {
                row: rect.y + buttons.row,
                previous: rect.x + buttons.previous.start..rect.x + buttons.previous.end,
                next: rect.x + buttons.next.start..rect.x + buttons.next.end,
            });
    }

    fn direction_at(&self, column: u16, row: u16) -> Option<Direction> {
        let buttons = self.buttons.as_ref()?;
        if row != buttons.row {
            None
        } else if buttons.previous.contains(&column) {
            Some(Direction::Previous)
        } else if buttons.next.contains(&column) {
            Some(Direction::Next)
        } else {
            None
        }
    }

    pub(super) fn covers(&self, column: u16, row: u16) -> bool {
        self.covered
            .iter()
            .any(|rect| rect.contains((column, row).into()))
    }

    pub(super) fn button_at(&self, column: u16, row: u16) -> bool {
        self.direction_at(column, row).is_some()
    }

    /// Hover and click the navigation labels. Returns whether the event was
    /// consumed and whether the panel needs a redraw. Wheel events always
    /// fall through so the transcript still scrolls under the panel.
    pub fn mouse(&mut self, event: MouseEvent) -> (bool, bool) {
        if matches!(
            event.kind,
            MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
                | MouseEventKind::ScrollLeft
                | MouseEventKind::ScrollRight
        ) {
            return (false, false);
        }
        let direction = self.direction_at(event.column, event.row);
        let redraw = direction != self.hover;
        self.hover = direction;
        match direction {
            Some(direction) if event.kind == MouseEventKind::Down(MouseButton::Left) => {
                self.navigate(direction);
                (true, true)
            }
            _ if event.kind == MouseEventKind::Down(MouseButton::Left)
                && self.covers(event.column, event.row) =>
            {
                (true, redraw)
            }
            _ => (false, redraw),
        }
    }

    /// The upstream focus-out: no navigation label stays underlined. Returns whether one was.
    pub fn clear_hover(&mut self) -> bool {
        self.hover.take().is_some()
    }

    /// Highlight every visible match under the panel. `area` excludes the
    /// scrollbar column and `top` is the first transcript row shown.
    pub fn highlight(&self, buffer: &mut Buffer, area: Rect, top: usize) {
        // Retain the selection key for the next refresh, but never paint
        // the old document's coordinates onto different text.
        if self.pending {
            return;
        }
        let Some(selected) = self.selected else {
            return;
        };
        let matches = self.index.matches();
        let bottom = top + usize::from(area.height);
        let colors = role("searchMatchBg").patch(role("searchMatchText"));
        let first = matches.partition_point(|found| found.last().row < top);
        for (index, found) in matches.iter().enumerate().skip(first) {
            if found.first().row >= bottom {
                break;
            }
            let style = if index == selected {
                colors.add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                colors.add_modifier(Modifier::UNDERLINED)
            };
            for segment in found.segments() {
                if !(top..bottom).contains(&segment.row) {
                    continue;
                }
                let y = area.y + (segment.row - top) as u16;
                for x in segment.start..segment.end.min(usize::from(area.width)) {
                    buffer[(area.x + x as u16, y)].set_style(style);
                }
            }
        }
    }
}

/// The upstream overlay options `{ anchor: "top-right", width: "40%", minWidth: 32, margin: 1 }`.
pub(super) fn overlay_rect(area: Rect) -> Option<Rect> {
    let available = area.width.saturating_sub(2).max(1);
    let width = ((u32::from(area.width) * 2 / 5) as u16)
        .max(32)
        .min(available);
    let x = area.x + 1 + available - width;
    (x + width <= area.right() && area.height > 1).then(|| Rect::new(x, area.y + 1, width, 3))
}

/// The upstream `Input` with prompt `" "`: horizontal scrolling around a reversed
/// cursor cell, or a dim placeholder whose first cell carries the cursor.
fn input_spans(text: &str, cursor: usize, width: usize) -> Vec<Span<'static>> {
    let available = width.saturating_sub(1);
    if available == 0 {
        return vec![Span::raw(truncate(" ", width, ""))];
    }
    let reversed = Style::new().add_modifier(Modifier::REVERSED);
    let mut spans = vec![Span::raw(" ")];
    if text.is_empty() {
        let dim = Style::new().add_modifier(Modifier::DIM);
        let placeholder = truncate(PLACEHOLDER, available, "");
        let first = placeholder.graphemes(true).next().unwrap_or(" ");
        let rest = &placeholder[first.len().min(placeholder.len())..];
        let used = first.width() + rest.width();
        spans.push(Span::styled(first.to_owned(), dim.patch(reversed)));
        spans.push(Span::styled(rest.to_owned(), dim));
        spans.push(Span::raw(" ".repeat(available.saturating_sub(used))));
        return spans;
    }
    let total = text.width();
    let (visible, cursor) = if total < available {
        (text, cursor)
    } else {
        let scroll_width = if cursor == text.len() {
            available - 1
        } else {
            available
        };
        if scroll_width == 0 {
            ("", 0)
        } else {
            let cursor_column = text[..cursor].width();
            let half = scroll_width / 2;
            let start = if cursor_column < half {
                0
            } else if cursor_column > total.saturating_sub(half) {
                total.saturating_sub(scroll_width)
            } else {
                cursor_column.saturating_sub(half)
            };
            let visible = slice_columns(text, start, scroll_width);
            let before = slice_columns(text, start, cursor_column - start);
            (visible, before.len())
        }
    };
    let at = visible[cursor..].graphemes(true).next().unwrap_or(" ");
    let before = &visible[..cursor];
    let after = &visible[(cursor + at.len()).min(visible.len())..];
    let used = before.width() + at.width() + after.width();
    spans.push(Span::raw(before.to_owned()));
    spans.push(Span::styled(at.to_owned(), reversed));
    spans.push(Span::raw(after.to_owned()));
    spans.push(Span::raw(" ".repeat(available.saturating_sub(used))));
    spans
}

/// The upstream strict `sliceByColumn`: graphemes that start inside the range and
/// end within it. Returns a contiguous slice of `text`.
pub(super) fn slice_columns(text: &str, start: usize, length: usize) -> &str {
    let end = start + length;
    let (mut first, mut last, mut column) = (None, 0, 0);
    for (offset, grapheme) in text.grapheme_indices(true) {
        let width = grapheme.width();
        if column >= start && column < end && column + width <= end {
            first.get_or_insert(offset);
            last = offset + grapheme.len();
        } else if column >= end {
            break;
        }
        column += width;
    }
    first.map_or("", |first| &text[first..last])
}

fn clip_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let mut remaining = width;
    let mut clipped = Vec::with_capacity(spans.len());
    for span in spans {
        let text = truncate(&span.content, remaining, "");
        remaining -= text.width();
        clipped.push(Span::styled(text, span.style));
    }
    clipped
}

#[cfg(test)]
mod tests;
