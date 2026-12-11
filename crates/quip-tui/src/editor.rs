//! Bounded plain-text editing. Byte offsets always refer to grapheme boundaries.

use std::{cell::RefCell, collections::VecDeque, fmt};
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};
use unicode_width::UnicodeWidthStr;

pub(crate) const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_HISTORY_ENTRIES: usize = 100;
const MAX_HISTORY_BYTES: usize = 8 * 1024 * 1024;
const TAB_STOP: usize = 4;
const MAX_RENDER_GRAPHEME_BYTES: usize = 1024;
const CHECKPOINT_STRIDE: usize = 4096;
const MAX_EDIT_RECORDS: usize = 100;
const MAX_EDIT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EditError {
    TooLong,
}

impl fmt::Display for EditError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("input exceeds the 4 MiB editor limit")
    }
}

impl std::error::Error for EditError {}

#[derive(Clone, Debug, Default)]
pub(crate) struct Editor {
    text: String,
    cursor: usize,
    preferred_column: Option<usize>,
    history: VecDeque<String>,
    history_bytes: usize,
    history_index: Option<usize>,
    draft: Option<(String, usize)>,
    layout: RefCell<LayoutCache>,
    edits: EditHistory,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum LastEdit {
    #[default]
    Other,
    Typing,
    Kill,
    Yank {
        start: usize,
        end: usize,
    },
}

#[derive(Clone, Debug)]
struct UndoEdit {
    start: usize,
    inserted: usize,
    removed: String,
    cursor: usize,
}

#[derive(Clone, Debug, Default)]
struct EditHistory {
    undo: VecDeque<UndoEdit>,
    undo_bytes: usize,
    kills: VecDeque<String>,
    kill_bytes: usize,
    last: LastEdit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EditorView {
    pub lines: Vec<String>,
    /// Zero-based display coordinates within `lines`, in terminal cells.
    pub cursor: (u16, u16),
}

impl Editor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn layout_width(&self) -> u16 {
        match self.layout.borrow().width as u16 {
            0 => 80,
            width => width,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Rejects overflow without changing the text, selection, or history draft.
    pub fn insert(&mut self, text: &str) -> Result<(), EditError> {
        let normalized = normalize(text, MAX_INPUT_BYTES - self.text.len())?;
        if normalized.is_empty() {
            return Ok(());
        }
        self.replace(self.cursor, self.cursor, &normalized, false);
        self.edits.last = LastEdit::Other;
        Ok(())
    }

    pub fn type_character(&mut self, ch: char) -> Result<(), EditError> {
        let mut encoded = [0; 4];
        let normalized = normalize(
            ch.encode_utf8(&mut encoded),
            MAX_INPUT_BYTES - self.text.len(),
        )?;
        if normalized.is_empty() {
            return Ok(());
        }
        let merge = self.edits.last == LastEdit::Typing && !ch.is_whitespace();
        self.replace(self.cursor, self.cursor, &normalized, merge);
        self.edits.last = LastEdit::Typing;
        Ok(())
    }

    /// Apply completion to the characters before the caret and retain its
    /// suffix. As in the reference TUI, a value that ends in a space keeps a
    /// space that follows the caret.
    pub fn complete(
        &mut self,
        start: usize,
        value: &str,
        consume_quote: bool,
        inside_quote: bool,
    ) -> Result<(), EditError> {
        if start > self.cursor || !self.text.is_char_boundary(start) {
            return Ok(());
        }
        let mut end = self.cursor;
        if consume_quote && self.text[end..].starts_with('"') {
            end += 1;
        }
        let free = MAX_INPUT_BYTES - (self.text.len() - (end - start));
        let normalized = normalize(value, free)?;
        self.replace(start, end, &normalized, false);
        if inside_quote {
            self.cursor = next_boundary(&self.text, start + normalized.len() - 1);
        }
        self.edits.last = LastEdit::Other;
        Ok(())
    }

    pub fn set_text(&mut self, text: &str) -> Result<(), EditError> {
        let normalized = normalize(text, MAX_INPUT_BYTES)?;
        self.layout.get_mut().clear();
        self.leave_history();
        self.reset_undo();
        self.cursor = normalized.len();
        self.text = normalized;
        self.preferred_column = None;
        Ok(())
    }

    pub fn take(&mut self) -> String {
        self.layout.get_mut().clear();
        self.leave_history();
        self.reset_undo();
        self.cursor = 0;
        self.preferred_column = None;
        std::mem::take(&mut self.text)
    }

    pub fn left(&mut self) {
        self.cursor = self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(offset, _)| offset);
        self.preferred_column = None;
        self.edits.last = LastEdit::Other;
    }

    pub fn right(&mut self) {
        self.cursor += self.text[self.cursor..]
            .graphemes(true)
            .next()
            .map_or(0, str::len);
        self.preferred_column = None;
        self.edits.last = LastEdit::Other;
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let end = self.cursor;
        let start = self.text[..end]
            .grapheme_indices(true)
            .next_back()
            .unwrap()
            .0;
        self.replace(start, end, "", false);
        self.edits.last = LastEdit::Other;
    }

    pub fn delete(&mut self) {
        let Some(grapheme) = self.text[self.cursor..].graphemes(true).next() else {
            return;
        };
        let end = self.cursor + grapheme.len();
        self.replace(self.cursor, end, "", false);
        self.edits.last = LastEdit::Other;
    }

    /// Move to the beginning of the current logical line.
    pub fn home(&mut self) {
        self.cursor = line_start(&self.text, self.cursor);
        self.preferred_column = None;
        self.edits.last = LastEdit::Other;
    }

    /// Move to the end of the current logical line.
    pub fn end(&mut self) {
        self.cursor = line_end(&self.text, self.cursor);
        self.preferred_column = None;
        self.edits.last = LastEdit::Other;
    }

    pub fn word_left(&mut self) {
        self.cursor = word_left(&self.text, self.cursor);
        self.preferred_column = None;
        self.edits.last = LastEdit::Other;
    }

    pub fn word_right(&mut self) {
        self.cursor = word_right(&self.text, self.cursor);
        self.preferred_column = None;
        self.edits.last = LastEdit::Other;
    }

    pub fn kill_word_left(&mut self) {
        self.kill(word_left(&self.text, self.cursor), self.cursor, true);
    }

    pub fn kill_word_right(&mut self) {
        self.kill(self.cursor, word_right(&self.text, self.cursor), false);
    }

    pub fn kill_to_start(&mut self) {
        let start = line_start(&self.text, self.cursor);
        let start = if start == self.cursor {
            start.saturating_sub(1)
        } else {
            start
        };
        self.kill(start, self.cursor, true);
    }

    pub fn kill_to_end(&mut self) {
        let end = line_end(&self.text, self.cursor);
        let end = if end == self.cursor {
            (end + 1).min(self.text.len())
        } else {
            end
        };
        self.kill(self.cursor, end, false);
    }

    pub fn clear(&mut self) {
        if self.text.is_empty() {
            return;
        }
        self.replace(0, self.text.len(), "", false);
        self.edits.last = LastEdit::Other;
    }

    pub fn undo(&mut self) {
        let Some(edit) = self.edits.undo.pop_back() else {
            return;
        };
        self.edits.undo_bytes -= edit.removed.len();
        self.leave_history();
        self.text
            .replace_range(edit.start..edit.start + edit.inserted, &edit.removed);
        self.invalidate_edit(edit.start);
        self.cursor = edit.cursor;
        self.preferred_column = None;
        self.edits.last = LastEdit::Other;
    }

    pub fn yank(&mut self) -> Result<(), EditError> {
        let Some(text) = self.edits.kills.back() else {
            return Ok(());
        };
        if self.text.len() + text.len() > MAX_INPUT_BYTES {
            return Err(EditError::TooLong);
        }
        let text = text.clone();
        let start = self.cursor;
        self.replace(start, start, &text, false);
        self.edits.last = LastEdit::Yank {
            start,
            end: start + text.len(),
        };
        Ok(())
    }

    pub fn yank_pop(&mut self) -> Result<(), EditError> {
        let LastEdit::Yank { start, end } = self.edits.last else {
            return Ok(());
        };
        if self.edits.kills.len() < 2 {
            return Ok(());
        }
        let next = &self.edits.kills[self.edits.kills.len() - 2];
        if self.text.len() - (end - start) + next.len() > MAX_INPUT_BYTES {
            return Err(EditError::TooLong);
        }
        let text = next.clone();
        self.edits.kills.rotate_right(1);
        self.replace(start, end, &text, false);
        self.edits.last = LastEdit::Yank {
            start,
            end: start + text.len(),
        };
        Ok(())
    }

    pub fn jump(&mut self, ch: char, forward: bool) {
        let offset = if forward {
            self.text[self.cursor..]
                .char_indices()
                .skip(1)
                .find(|(_, current)| *current == ch)
                .map(|(offset, _)| self.cursor + offset)
        } else {
            self.text[..self.cursor].rfind(ch)
        };
        if let Some(offset) = offset {
            self.cursor = next_boundary(&self.text, offset);
        }
        self.edits.last = LastEdit::Other;
        self.preferred_column = None;
    }

    fn kill(&mut self, start: usize, end: usize, prepend: bool) {
        if start == end {
            return;
        }
        let killed = self.text[start..end].to_owned();
        self.edits.kill_bytes += killed.len();
        if self.edits.last == LastEdit::Kill
            && let Some(previous) = self.edits.kills.back_mut()
        {
            if prepend {
                previous.insert_str(0, &killed);
            } else {
                previous.push_str(&killed);
            }
        } else {
            self.edits.kills.push_back(killed);
        }
        while self.edits.kills.len() > MAX_EDIT_RECORDS || self.edits.kill_bytes > MAX_EDIT_BYTES {
            if let Some(removed) = self.edits.kills.pop_front() {
                self.edits.kill_bytes -= removed.len();
            }
        }
        self.replace(start, end, "", false);
        self.edits.last = LastEdit::Kill;
    }

    fn replace(&mut self, start: usize, end: usize, value: &str, coalesce: bool) {
        self.leave_history();
        let removed = self.text[start..end].to_owned();
        if coalesce
            && let Some(last) = self.edits.undo.back_mut()
            && start == last.start + last.inserted
        {
            last.inserted += value.len();
        } else {
            self.edits.undo_bytes += removed.len();
            self.edits.undo.push_back(UndoEdit {
                start,
                inserted: value.len(),
                removed,
                cursor: self.cursor,
            });
        }
        while self.edits.undo.len() > MAX_EDIT_RECORDS || self.edits.undo_bytes > MAX_EDIT_BYTES {
            if let Some(removed) = self.edits.undo.pop_front() {
                self.edits.undo_bytes -= removed.removed.len();
            }
        }
        self.text.replace_range(start..end, value);
        self.invalidate_edit(start);
        self.cursor = next_boundary(&self.text, start + value.len());
        self.preferred_column = None;
    }

    fn reset_undo(&mut self) {
        self.edits.undo.clear();
        self.edits.undo_bytes = 0;
        self.edits.last = LastEdit::Other;
    }

    /// Preserve the desired cell column while traversing logical lines.
    pub fn up(&mut self) {
        self.edits.last = LastEdit::Other;
        let start = line_start(&self.text, self.cursor);
        if start == 0 {
            return;
        }
        let column = self
            .preferred_column
            .unwrap_or_else(|| line_width(&self.text[start..self.cursor]));
        let previous_end = start - 1;
        let previous_start = line_start(&self.text, previous_end);
        self.cursor =
            previous_start + offset_for_column(&self.text[previous_start..previous_end], column);
        self.preferred_column = Some(column);
    }

    pub fn down(&mut self) {
        self.edits.last = LastEdit::Other;
        let end = line_end(&self.text, self.cursor);
        if end == self.text.len() {
            return;
        }
        let start = line_start(&self.text, self.cursor);
        let column = self
            .preferred_column
            .unwrap_or_else(|| line_width(&self.text[start..self.cursor]));
        let next_start = end + 1;
        let next_end = line_end(&self.text, next_start);
        self.cursor = next_start + offset_for_column(&self.text[next_start..next_end], column);
        self.preferred_column = Some(column);
    }

    /// Arrow keys walk rendered rows, then browse history at the editor's edge.
    pub fn navigate_up(&mut self, width: u16) {
        if width == 0 {
            self.up();
        } else if !self.move_visual(-1, width) {
            if self.is_empty() || self.history_index.is_some() || self.cursor == 0 {
                self.history_previous();
            } else {
                self.home();
            }
        }
    }

    pub fn navigate_down(&mut self, width: u16) {
        if width == 0 {
            self.down();
        } else if !self.move_visual(1, width) {
            if self.history_index.is_some() {
                self.history_next();
            } else {
                self.end();
            }
        }
    }

    pub fn page(&mut self, down: bool, width: u16, rows: u16) {
        if width != 0 {
            let rows = rows as isize;
            self.move_visual(if down { rows } else { -rows }, width);
        }
    }

    fn move_visual(&mut self, delta: isize, width: u16) -> bool {
        let width = usize::from(width);
        let cache = self.layout.get_mut();
        let origin = logical_window_start(&self.text, self.cursor, delta.unsigned_abs() + 1);
        if cache.width != width || cache.points.first().is_none_or(|point| point.byte > origin) {
            cache.reset(width, origin);
        }
        let cursor_column = cache.cursor_column;
        let (row, column) =
            cache
                .locate(&self.text, self.cursor)
                .place(&self.text, width, cursor_column);
        let target = row.saturating_add_signed(delta);
        if target == row {
            return false;
        }
        let desired = self.preferred_column.unwrap_or(column);
        let checkpoint = cache.points.partition_point(|point| point.row < target);
        let mut position = cache.points[checkpoint.saturating_sub(1)];
        let mut selected = None;
        loop {
            let (line, column) = position.place(&self.text, width, cursor_column);
            if line > target || (line == target && column > desired && selected.is_some()) {
                break;
            }
            if line == target {
                selected = Some(position.byte);
            }
            if position.byte == self.text.len() {
                if selected.is_none() && delta > 1 {
                    selected = Some(position.byte);
                }
                break;
            }
            let grapheme = cache.grapheme(&self.text, position.byte);
            position.advance(grapheme, width, |_, _| {});
        }
        let Some(selected) = selected else {
            return false;
        };
        self.cursor = selected;
        self.preferred_column = Some(desired);
        self.edits.last = LastEdit::Other;
        true
    }

    pub fn record_history(&mut self, text: &str) {
        let Ok(mut text) = normalize(text, MAX_INPUT_BYTES) else {
            return;
        };
        if text.trim().is_empty() || self.history.back() == Some(&text) {
            return;
        }
        self.leave_history();
        if let Some(index) = self.history.iter().position(|entry| entry == &text) {
            self.history.remove(index);
            self.history_bytes -= text.len();
        }
        // Control-heavy input can normalize to a tiny entry. Do not retain the
        // raw paste's allocation for every history slot.
        text.shrink_to_fit();
        self.history_bytes += text.len();
        self.history.push_back(text);
        while self.history.len() > MAX_HISTORY_ENTRIES || self.history_bytes > MAX_HISTORY_BYTES {
            if let Some(removed) = self.history.pop_front() {
                self.history_bytes -= removed.len();
            }
        }
    }

    pub fn history_previous(&mut self) {
        if self.history.is_empty() || self.history_index == Some(0) {
            return;
        }
        let index = match self.history_index {
            Some(index) => index - 1,
            None => {
                self.draft = Some((self.text.clone(), self.cursor));
                self.history.len() - 1
            }
        };
        self.reset_undo();
        self.text.clone_from(&self.history[index]);
        self.layout.get_mut().clear();
        self.cursor = 0;
        self.history_index = Some(index);
        self.preferred_column = None;
    }

    pub fn history_next(&mut self) {
        let Some(index) = self.history_index else {
            return;
        };
        self.reset_undo();
        self.layout.get_mut().clear();
        if index + 1 < self.history.len() {
            self.history_index = Some(index + 1);
            self.text.clone_from(&self.history[index + 1]);
            self.cursor = self.text.len();
        } else {
            let (text, cursor) = self.draft.take().unwrap_or_default();
            self.text = text;
            self.cursor = cursor;
            self.history_index = None;
        }
        self.preferred_column = None;
    }

    /// Wraps by grapheme cell width and allocates only the visible viewport.
    /// The cursor stays visible. A glyph wider than the viewport, or an unusually
    /// large grapheme, is shown as a replacement glyph without changing input.
    /// Sparse checkpoints make repeated frames and edits near the cursor local;
    /// a cold view starts only a few logical lines before the cursor when possible.
    pub fn display(&self, width: u16, height: u16) -> EditorView {
        self.view(width, height, false)
    }

    /// [`Editor::display`] for a caller that keeps one more column after
    /// `width` for the cursor, as the upstream editor keeps its right padding or a
    /// reserved last column. A cursor at the end of a line that exactly
    /// fills `width` stands in that column, at `width`, instead of opening
    /// a row, and the arrow keys treat it as on that row, as the upstream
    /// `layoutText` and visual line map do.
    pub fn display_with_cursor_column(&self, width: u16, height: u16) -> EditorView {
        self.view(width, height, true)
    }

    fn view(&self, width: u16, height: u16, cursor_column: bool) -> EditorView {
        if width == 0 || height == 0 {
            return EditorView {
                lines: Vec::new(),
                cursor: (0, 0),
            };
        }
        let width = usize::from(width);
        let height = usize::from(height);
        let mut cache = self.layout.borrow_mut();
        cache.cursor_column = cursor_column;
        let restart = cache.width != width
            || cache
                .points
                .first()
                .is_none_or(|point| point.byte > self.cursor);
        if restart {
            cache.reset(width, logical_window_start(&self.text, self.cursor, height));
        } else if cache
            .points
            .last()
            .is_some_and(|point| self.cursor.saturating_sub(point.byte) > CHECKPOINT_STRIDE * 4)
        {
            let local_start = logical_window_start(&self.text, self.cursor, height);
            if local_start > cache.points.last().expect("initialized cache").byte {
                cache.reset(width, local_start);
            }
        }
        let mut cursor =
            cache
                .locate(&self.text, self.cursor)
                .place(&self.text, width, cursor_column);
        // Moving upward can expose lines before a previously local cache origin.
        if cursor.0 < height - 1 && cache.points[0].byte > 0 {
            let local_start = logical_window_start(&self.text, self.cursor, height);
            if local_start < cache.points[0].byte {
                cache.reset(width, local_start);
                cursor =
                    cache
                        .locate(&self.text, self.cursor)
                        .place(&self.text, width, cursor_column);
            }
        }
        let start = cursor.0.saturating_sub(height - 1);
        let stop = start + height;
        // Start before the requested row, so a checkpoint in its middle cannot
        // omit the row's leading cells.
        let checkpoint = cache.points.partition_point(|point| point.row < start);
        let mut position = cache.points[checkpoint.saturating_sub(1)];
        let mut lines = Vec::<String>::new();
        while position.byte < self.text.len() {
            if position.cursor(width).0 >= stop {
                break;
            }
            let grapheme = cache.grapheme(&self.text, position.byte);
            position.advance(grapheme, width, |row, fragment| {
                if (start..stop).contains(&row) {
                    let index = row - start;
                    while lines.len() <= index {
                        lines.push(String::new());
                    }
                    lines[index].push_str(fragment);
                }
            });
        }
        let rows = position.place(&self.text, width, cursor_column).0 + 1;
        while lines.len() < (rows.saturating_sub(start)).min(height) {
            lines.push(String::new());
        }
        EditorView {
            lines,
            cursor: (cursor.1 as u16, (cursor.0 - start) as u16),
        }
    }

    fn leave_history(&mut self) {
        self.history_index = None;
        self.draft = None;
    }

    fn invalidate_edit(&mut self, offset: usize) {
        let mut cursor = GraphemeCursor::new(offset, self.text.len(), true);
        let affected = if cursor
            .is_boundary(&self.text, 0)
            .expect("complete grapheme context")
        {
            offset
        } else {
            cursor
                .prev_boundary(&self.text, 0)
                .expect("complete grapheme context")
                .unwrap_or(0)
        };
        self.layout.get_mut().invalidate_from(affected);
    }
}

fn next_boundary(text: &str, offset: usize) -> usize {
    let mut cursor = GraphemeCursor::new(offset, text.len(), true);
    // Complete text provides every chunk/context requested by the segmenter.
    if cursor
        .is_boundary(text, 0)
        .expect("complete grapheme context")
    {
        offset
    } else {
        cursor
            .next_boundary(text, 0)
            .expect("complete grapheme context")
            .unwrap_or(text.len())
    }
}

fn logical_window_start(text: &str, cursor: usize, height: usize) -> usize {
    let mut start = line_start(text, cursor);
    for _ in 1..height {
        if start == 0 {
            break;
        }
        start = line_start(text, start - 1);
    }
    start
}

fn line_start(text: &str, cursor: usize) -> usize {
    text[..cursor].rfind('\n').map_or(0, |index| index + 1)
}

fn line_end(text: &str, cursor: usize) -> usize {
    text[cursor..]
        .find('\n')
        .map_or(text.len(), |index| cursor + index)
}

#[derive(PartialEq, Eq)]
enum WordKind {
    Space,
    Word,
    Punctuation,
}

fn word_kind(grapheme: &str) -> WordKind {
    if grapheme.chars().all(char::is_whitespace) {
        WordKind::Space
    } else if grapheme.chars().any(char::is_alphanumeric) || grapheme == "_" {
        WordKind::Word
    } else {
        WordKind::Punctuation
    }
}

fn word_left(text: &str, cursor: usize) -> usize {
    let start = line_start(text, cursor);
    if cursor == start {
        return start.saturating_sub(1);
    }
    let mut graphemes = text[start..cursor].grapheme_indices(true).rev().peekable();
    let mut offset = cursor;
    while graphemes
        .peek()
        .is_some_and(|(_, grapheme)| word_kind(grapheme) == WordKind::Space)
    {
        offset = start + graphemes.next().unwrap().0;
    }
    if let Some((_, first)) = graphemes.peek() {
        let kind = word_kind(first);
        while graphemes
            .peek()
            .is_some_and(|(_, grapheme)| word_kind(grapheme) == kind)
        {
            offset = start + graphemes.next().unwrap().0;
        }
    }
    offset
}

fn word_right(text: &str, cursor: usize) -> usize {
    let end = line_end(text, cursor);
    if cursor == end {
        return (end + 1).min(text.len());
    }
    let mut graphemes = text[cursor..end].graphemes(true).peekable();
    let mut offset = cursor;
    while graphemes
        .peek()
        .is_some_and(|grapheme| word_kind(grapheme) == WordKind::Space)
    {
        offset += graphemes.next().unwrap().len();
    }
    if let Some(first) = graphemes.peek() {
        let kind = word_kind(first);
        while graphemes
            .peek()
            .is_some_and(|grapheme| word_kind(grapheme) == kind)
        {
            offset += graphemes.next().unwrap().len();
        }
    }
    offset
}

fn cell_width(grapheme: &str, column: usize) -> usize {
    if grapheme == "\t" {
        TAB_STOP - column % TAB_STOP
    } else if grapheme.len() > MAX_RENDER_GRAPHEME_BYTES {
        1
    } else {
        grapheme.width().max(1)
    }
}

fn line_width(text: &str) -> usize {
    text.graphemes(true)
        .fold(0, |column, grapheme| column + cell_width(grapheme, column))
}

fn offset_for_column(text: &str, desired: usize) -> usize {
    let mut column = 0;
    for (offset, grapheme) in text.grapheme_indices(true) {
        column += cell_width(grapheme, column);
        if column > desired {
            return offset;
        }
    }
    text.len()
}

#[derive(Clone, Copy, Debug, Default)]
struct Position {
    byte: usize,
    row: usize,
    column: usize,
}

impl Position {
    fn cursor(self, width: usize) -> (usize, usize) {
        if self.column == width {
            (self.row + 1, 0)
        } else {
            (self.row, self.column)
        }
    }

    /// Where a cursor at this position is drawn in `text`. After a full row
    /// it starts the next row, unless it ends its line and the caller keeps
    /// a `cursor_column` after the row.
    fn place(self, text: &str, width: usize, cursor_column: bool) -> (usize, usize) {
        let line_end = matches!(text.as_bytes().get(self.byte), None | Some(b'\n'));
        if cursor_column && line_end && self.column == width {
            (self.row, self.column)
        } else {
            self.cursor(width)
        }
    }

    fn advance(&mut self, grapheme: &str, width: usize, mut write: impl FnMut(usize, &str)) {
        self.byte += grapheme.len();
        if grapheme == "\n" {
            self.row += 1;
            self.column = 0;
            return;
        }
        // Defer the physical wrap so a newline after an exactly full row does
        // not produce a second blank row. A cursor at that boundary still fits.
        if self.column == width {
            self.row += 1;
            self.column = 0;
        }
        if grapheme == "\t" {
            let spaces = cell_width(grapheme, self.column);
            for _ in 0..spaces {
                if self.column == width {
                    self.row += 1;
                    self.column = 0;
                }
                write(self.row, " ");
                self.column += 1;
            }
            return;
        }
        let cells = cell_width(grapheme, self.column);
        let (rendered, cells) = if grapheme.len() > MAX_RENDER_GRAPHEME_BYTES || cells > width {
            ("�", 1)
        } else {
            (grapheme, cells)
        };
        if self.column + cells > width {
            self.row += 1;
            self.column = 0;
        }
        if rendered.width() == 0 {
            // An isolated combining cluster must not modify a border cell.
            write(self.row, "◌");
        }
        write(self.row, rendered);
        self.column += cells;
    }
}

#[derive(Clone, Debug, Default)]
struct LayoutCache {
    width: usize,
    /// Whether the last view kept a column after `width` for the cursor,
    /// which the arrow keys follow.
    cursor_column: bool,
    points: Vec<Position>,
    large_graphemes: Vec<std::ops::Range<usize>>,
}

impl LayoutCache {
    fn clear(&mut self) {
        self.points.clear();
        self.large_graphemes.clear();
    }

    fn reset(&mut self, width: usize, origin: usize) {
        self.width = width;
        self.clear();
        self.points.push(Position {
            byte: origin,
            ..Position::default()
        });
    }

    fn invalidate_from(&mut self, byte: usize) {
        let keep = self.points.partition_point(|point| point.byte <= byte);
        self.points.truncate(keep);
        let keep = self
            .large_graphemes
            .partition_point(|range| range.end <= byte);
        self.large_graphemes.truncate(keep);
    }

    fn locate(&mut self, text: &str, byte: usize) -> Position {
        let checkpoint = self.points.partition_point(|point| point.byte <= byte);
        let mut position = self.points[checkpoint.saturating_sub(1)];
        while position.byte < byte {
            let grapheme = self.grapheme(text, position.byte);
            position.advance(grapheme, self.width, |_, _| {});
            if position
                .byte
                .saturating_sub(self.points.last().expect("initialized cache").byte)
                >= CHECKPOINT_STRIDE
            {
                self.points.push(position);
            }
        }
        position
    }

    fn grapheme<'a>(&mut self, text: &'a str, byte: usize) -> &'a str {
        let index = self
            .large_graphemes
            .partition_point(|range| range.start < byte);
        if let Some(range) = self
            .large_graphemes
            .get(index)
            .filter(|range| range.start == byte)
        {
            return &text[range.clone()];
        }
        let grapheme = text[byte..]
            .graphemes(true)
            .next()
            .expect("nonempty remaining text");
        if grapheme.len() > MAX_RENDER_GRAPHEME_BYTES {
            self.large_graphemes
                .insert(index, byte..byte + grapheme.len());
        }
        grapheme
    }
}

#[derive(Clone, Copy)]
enum Escape {
    None,
    Start,
    Csi,
    String,
    StringTerminator,
}

fn normalize(input: &str, limit: usize) -> Result<String, EditError> {
    // Bound work even for an enormous paste made entirely of discarded controls.
    if input.len() > MAX_INPUT_BYTES * 4 {
        return Err(EditError::TooLong);
    }
    let mut output = String::with_capacity(input.len().min(limit));
    let mut escape = Escape::None;
    let mut previous_cr = false;
    for character in input.chars() {
        match escape {
            Escape::Start => {
                escape = match character {
                    '[' => Escape::Csi,
                    ']' | 'P' | 'X' | '^' | '_' => Escape::String,
                    _ => Escape::None,
                };
                continue;
            }
            Escape::Csi => {
                if ('@'..='~').contains(&character) {
                    escape = Escape::None;
                }
                continue;
            }
            Escape::String => {
                escape = match character {
                    '\u{7}' | '\u{9c}' => Escape::None,
                    '\u{1b}' => Escape::StringTerminator,
                    _ => Escape::String,
                };
                continue;
            }
            Escape::StringTerminator => {
                escape = if character == '\\' {
                    Escape::None
                } else {
                    Escape::String
                };
                continue;
            }
            Escape::None => {}
        }
        match character {
            '\u{1b}' => {
                escape = Escape::Start;
                continue;
            }
            '\u{9b}' => {
                escape = Escape::Csi;
                continue;
            }
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => {
                escape = Escape::String;
                continue;
            }
            _ => {}
        }
        let normalized = match character {
            '\r' => Some('\n'),
            '\n' if previous_cr => None,
            '\n' | '\t' => Some(character),
            _ if character.is_control() => None,
            _ => Some(character),
        };
        previous_cr = character == '\r';
        if let Some(character) = normalized {
            if output.len() + character.len_utf8() > limit {
                return Err(EditError::TooLong);
            }
            output.push(character);
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_word_undo_and_yank_preserve_grapheme_boundaries() {
        let mut editor = Editor::new();
        for ch in "qu café\u{301}".chars() {
            editor.type_character(ch).unwrap();
        }
        assert_eq!(editor.text(), "qu café\u{301}");
        editor.undo();
        assert_eq!(editor.text(), "qu");
        editor.undo();
        assert!(editor.is_empty());

        editor.set_text("alpha — βeta").unwrap();
        editor.kill_word_left();
        assert_eq!(editor.text(), "alpha — ");
        editor.word_left();
        editor.kill_word_left();
        assert_eq!(editor.text(), "— ");
        editor.yank().unwrap();
        assert_eq!(editor.text(), "alpha — ");
        editor.yank_pop().unwrap();
        assert_eq!(editor.text(), "βeta— ");
        editor.undo();
        assert_eq!(editor.text(), "alpha — ");
    }

    #[test]
    fn visual_arrows_move_across_wrapped_rows_before_browsing_history() {
        let mut editor = Editor::new();
        editor.record_history("older prompt");
        editor.set_text("123456789").unwrap();
        editor.navigate_up(5);
        assert_eq!(editor.cursor(), 4);
        editor.navigate_up(5);
        assert_eq!(editor.cursor(), 0);
        editor.navigate_up(5);
        assert_eq!(editor.text(), "older prompt");
        assert_eq!(editor.cursor(), 0);
        editor.navigate_down(5);
        assert_eq!(editor.text(), "older prompt");
        assert!(editor.cursor() > 0);
        editor.navigate_down(5);
        editor.navigate_down(5);
        assert_eq!(editor.text(), "123456789");
        assert_eq!(editor.cursor(), 0);
    }

    #[test]
    fn grapheme_editing_preserves_utf8_and_combined_characters() {
        let mut editor = Editor::new();
        editor.insert("aé👩‍💻e\u{301}界").unwrap();
        editor.left();
        assert_eq!(&editor.text()[editor.cursor()..], "界");
        editor.backspace();
        assert_eq!(editor.text(), "aé👩‍💻界");
        editor.left();
        editor.delete();
        assert_eq!(editor.text(), "aé界");
        editor.home();
        editor.right();
        editor.insert("\u{301}").unwrap();
        assert_eq!(editor.text(), "a\u{301}é界");
        editor.left();
        assert_eq!(editor.cursor(), 0);
        editor.right();
        assert_eq!(editor.cursor(), "a\u{301}".len());
    }

    #[test]
    fn insertion_that_joins_clusters_keeps_cursor_at_a_boundary() {
        let mut editor = Editor::new();
        editor.set_text("👩💻").unwrap();
        editor.left();
        editor.insert("\u{200d}").unwrap();
        assert_eq!(editor.text(), "👩‍💻");
        assert_eq!(editor.cursor(), editor.text().len());
        editor.backspace();
        assert!(editor.is_empty());
    }

    #[test]
    fn logical_line_movement_preserves_cell_column_through_short_lines() {
        let mut editor = Editor::new();
        editor.set_text("a界z\nx\n12345").unwrap();
        editor.left();
        editor.up();
        assert_eq!(editor.cursor(), "a界z\nx".len());
        editor.up();
        assert_eq!(editor.cursor(), "a界z".len());
        editor.down();
        editor.down();
        assert_eq!(&editor.text()[editor.cursor()..], "5");
        editor.home();
        assert_eq!(&editor.text()[editor.cursor()..], "12345");
        editor.end();
        assert_eq!(editor.cursor(), editor.text().len());
    }

    #[test]
    fn paste_normalizes_newlines_tabs_and_removes_terminal_sequences() {
        let mut editor = Editor::new();
        editor
            .insert(
                "a\r\nb\rc\t\u{1b}[31mred\u{1b}[0m\u{1b}]52;c;clipboard\u{7}x\u{0}\u{7f}\u{9b}2J",
            )
            .unwrap();
        assert_eq!(editor.text(), "a\nb\nc\tredx");
        let view = editor.display(20, 4);
        assert_eq!(view.lines, ["a", "b", "c   redx"]);
        assert!(
            view.lines
                .iter()
                .all(|line| !line.chars().any(char::is_control))
        );
    }

    #[test]
    fn overflow_rejection_is_atomic_for_insert_set_and_history_navigation() {
        let mut editor = Editor::new();
        editor.set_text("draft").unwrap();
        editor.record_history("old");
        editor.history_previous();
        let oversized = "x".repeat(MAX_INPUT_BYTES + 1);
        assert_eq!(editor.insert(&oversized), Err(EditError::TooLong));
        assert_eq!(editor.set_text(&oversized), Err(EditError::TooLong));
        assert_eq!(editor.text(), "old");
        editor.history_next();
        assert_eq!(editor.text(), "draft");
        editor.set_text(&"x".repeat(MAX_INPUT_BYTES)).unwrap();
        assert_eq!(editor.insert("界"), Err(EditError::TooLong));
        assert_eq!(editor.text().len(), MAX_INPUT_BYTES);
    }

    #[test]
    fn history_restores_draft_cursor_and_editing_recalled_text_starts_a_new_draft() {
        let mut editor = Editor::new();
        editor.record_history("second");
        editor.record_history("first");
        editor.record_history("second");
        editor.record_history("second");
        assert_eq!(editor.history_bytes, "firstsecond".len());
        editor.set_text("current").unwrap();
        editor.left();
        editor.history_previous();
        assert_eq!(editor.text(), "second");
        editor.history_previous();
        assert_eq!(editor.text(), "first");
        assert_eq!(editor.cursor(), 0);
        editor.history_next();
        assert_eq!(editor.cursor(), "second".len());
        editor.history_next();
        assert_eq!(editor.text(), "current");
        assert_eq!(editor.cursor(), 6);
        editor.history_previous();
        assert_eq!(editor.cursor(), 0);
        editor.end();
        editor.insert(" edited").unwrap();
        editor.history_next();
        assert_eq!(editor.text(), "second edited");
        assert_eq!(editor.take(), "second edited");
        assert!(editor.is_empty());
        assert_eq!(editor.cursor(), 0);
    }

    #[test]
    fn history_has_both_entry_and_byte_bounds() {
        let mut editor = Editor::new();
        for index in 0..200 {
            editor.record_history(&format!("entry {index}"));
        }
        assert_eq!(editor.history.len(), MAX_HISTORY_ENTRIES);
        assert_eq!(editor.history.front().unwrap(), "entry 100");
        for index in 0..3 {
            editor.record_history(&format!("{index:03}{}", "x".repeat(MAX_INPUT_BYTES - 3)));
        }
        assert_eq!(editor.history.len(), MAX_HISTORY_BYTES / MAX_INPUT_BYTES);
        assert_eq!(editor.history_bytes, MAX_HISTORY_BYTES);

        let mut editor = Editor::new();
        let controls = "\u{1b}[0m".repeat(20_000);
        for index in 0..100 {
            editor.record_history(&format!("{index}{controls}"));
        }
        assert!(editor.history.iter().map(String::capacity).sum::<usize>() <= MAX_HISTORY_BYTES);
    }

    #[test]
    fn viewport_wraps_wide_clusters_and_keeps_cursor_in_bounds() {
        let mut editor = Editor::new();
        editor.set_text("a界bcd").unwrap();
        let view = editor.display(4, 2);
        assert_eq!(view.lines, ["a界b", "cd"]);
        assert_eq!(view.cursor, (2, 1));
        editor.home();
        editor.right();
        assert_eq!(editor.display(4, 2).cursor, (1, 0));
        editor.set_text("abcd\nx").unwrap();
        assert_eq!(editor.display(4, 3).lines, ["abcd", "x"]);
        editor.set_text("abcd").unwrap();
        assert_eq!(editor.display(4, 2).cursor, (0, 1));
        assert_eq!(editor.display(4, 2).lines, ["abcd", ""]);
    }

    #[test]
    fn a_cursor_column_keeps_an_end_of_line_cursor_on_its_full_row() {
        let mut editor = Editor::new();
        editor.set_text("abcd").unwrap();
        let view = editor.display_with_cursor_column(4, 2);
        assert_eq!(view.lines, ["abcd"]);
        assert_eq!(view.cursor, (4, 0));
        // The row stays single wherever the cursor is.
        editor.home();
        let view = editor.display_with_cursor_column(4, 2);
        assert_eq!((view.lines, view.cursor), (vec!["abcd".to_owned()], (0, 0)));

        // Before a newline the cursor stays after the row, not on the next
        // line's first character.
        editor.set_text("abcd\nx").unwrap();
        editor.home();
        editor.up();
        editor.end();
        assert_eq!(editor.cursor, 4);
        assert_eq!(editor.display(4, 3).cursor, (0, 1));
        let view = editor.display_with_cursor_column(4, 3);
        assert_eq!(view.lines, ["abcd", "x"]);
        assert_eq!(view.cursor, (4, 0));

        // A wrapped line's last row keeps it too; inside the line the cursor
        // still starts the next row.
        editor.set_text("abcdefgh").unwrap();
        let view = editor.display_with_cursor_column(4, 3);
        assert_eq!(view.lines, ["abcd", "efgh"]);
        assert_eq!(view.cursor, (4, 1));
        editor.set_text("abcdefghijkl").unwrap();
        let view = editor.display_with_cursor_column(4, 2);
        assert_eq!(view.lines, ["efgh", "ijkl"]);
        assert_eq!(view.cursor, (4, 1));
        editor.home();
        for _ in 0..4 {
            editor.right();
        }
        assert_eq!(editor.display_with_cursor_column(4, 3).cursor, (0, 1));
    }

    #[test]
    fn arrow_keys_follow_a_cursor_in_the_cursor_column() {
        let mut editor = Editor::new();
        editor.set_text("abcdefgh").unwrap();
        editor.display_with_cursor_column(4, 3);
        // As upstream does, a row that continues on the next one takes at most its
        // last character's column.
        editor.navigate_up(editor.layout_width());
        assert_eq!(editor.cursor, 3);
        editor.navigate_down(editor.layout_width());
        assert_eq!(editor.cursor, 8);
        assert_eq!(editor.display_with_cursor_column(4, 3).cursor, (4, 1));

        editor.set_text("abcd\nxy").unwrap();
        editor.home();
        editor.up();
        editor.end();
        editor.display_with_cursor_column(4, 3);
        editor.navigate_down(editor.layout_width());
        assert_eq!(editor.cursor, 7);
        editor.navigate_up(editor.layout_width());
        assert_eq!(editor.cursor, 4);
        assert_eq!(editor.display_with_cursor_column(4, 3).cursor, (4, 0));
    }

    #[test]
    fn tiny_viewports_and_large_graphemes_never_exceed_the_view() {
        let mut editor = Editor::new();
        editor.set_text("界👩‍💻").unwrap();
        let view = editor.display(1, 3);
        assert_eq!(view.lines, ["�", "�", ""]);
        assert_eq!(view.cursor, (0, 2));
        assert!(editor.display(0, 3).lines.is_empty());
        assert!(editor.display(3, 0).lines.is_empty());
        editor
            .set_text(&format!("a{}", "\u{301}".repeat(2000)))
            .unwrap();
        let view = editor.display(10, 2);
        assert_eq!(view.lines, ["�"]);
        assert_eq!(view.cursor, (1, 0));
    }

    #[test]
    fn huge_line_only_allocates_visible_rows() {
        let mut editor = Editor::new();
        editor.set_text(&"x".repeat(MAX_INPUT_BYTES)).unwrap();
        let view = editor.display(20, 3);
        assert_eq!(view.lines.len(), 3);
        assert!(view.lines.iter().all(|line| line.len() <= 20));
        assert!(view.lines.iter().map(String::len).sum::<usize>() <= 60);
        assert!(view.cursor.0 < 20 && view.cursor.1 < 3);
        assert!(editor.layout.borrow().points.len() <= MAX_INPUT_BYTES / CHECKPOINT_STRIDE + 1);
        editor.home();
        assert_eq!(editor.display(20, 3).cursor, (0, 0));
    }

    #[test]
    fn giant_multiline_input_starts_layout_near_the_cursor() {
        let mut editor = Editor::new();
        let text = format!(
            "{}one\ntwo\nthree",
            "old\n".repeat((MAX_INPUT_BYTES - 13) / 4)
        );
        editor.insert(&text).unwrap();
        let before = editor.text().to_owned();
        assert!(editor.text().len() > MAX_INPUT_BYTES - 4);
        assert_eq!(editor.insert("overflow"), Err(EditError::TooLong));
        assert_eq!(editor.text(), before);
        assert_eq!(editor.display(20, 3).lines, ["one", "two", "three"]);
        assert!(editor.layout.borrow().points[0].byte > MAX_INPUT_BYTES - 1024);
        assert_eq!(editor.layout.borrow().points.len(), 1);
        editor.up();
        assert_eq!(editor.display(20, 3).lines, ["old", "one", "two"]);
        editor.down();
        assert_eq!(editor.display(20, 3).lines, ["one", "two", "three"]);
    }

    #[test]
    fn cached_layout_matches_a_fresh_layout_after_cluster_joins_and_edits() {
        let mut editor = Editor::new();
        editor
            .set_text(&format!(
                "{}👩💻{}\n{}",
                "a".repeat(CHECKPOINT_STRIDE - 1),
                "界b".repeat(CHECKPOINT_STRIDE),
                "last line".repeat(CHECKPOINT_STRIDE)
            ))
            .unwrap();
        editor.cursor = CHECKPOINT_STRIDE - 1 + "👩".len();
        editor.display(80, 3);
        editor.insert("\u{200d}").unwrap();
        let mut cold = editor.clone();
        cold.layout.get_mut().clear();
        assert_eq!(editor.display(80, 3), cold.display(80, 3));

        for index in 0..30 {
            let boundaries = editor
                .text
                .grapheme_indices(true)
                .map(|(byte, _)| byte)
                .collect::<Vec<_>>();
            editor.cursor = boundaries[(index * 97) % boundaries.len()];
            editor.display(80, 3);
            match index % 3 {
                0 => editor.insert("\u{301}界\n").unwrap(),
                1 => editor.backspace(),
                _ => editor.delete(),
            }
            let mut cold = editor.clone();
            cold.layout.get_mut().clear();
            assert_eq!(editor.display(80, 3), cold.display(80, 3));
        }
    }

    #[test]
    fn cached_large_grapheme_stays_local_when_editing_after_it() {
        let mut editor = Editor::new();
        editor
            .set_text(&format!("a{}x", "\u{301}".repeat(100_000)))
            .unwrap();
        assert_eq!(editor.display(80, 3).lines, ["�x"]);
        assert_eq!(editor.layout.borrow().large_graphemes.len(), 1);
        assert_eq!(
            editor.layout.borrow().large_graphemes.first(),
            Some(&(0..200_001))
        );
        editor.backspace();
        editor.insert("z").unwrap();
        assert_eq!(editor.layout.borrow().large_graphemes.len(), 1);
        assert_eq!(
            editor.layout.borrow().large_graphemes.first(),
            Some(&(0..200_001))
        );
        assert_eq!(editor.display(80, 3).lines, ["�z"]);
        editor.backspace();
        editor.backspace();
        assert!(editor.is_empty());
        assert!(editor.layout.borrow().large_graphemes.is_empty());
    }

    #[test]
    fn mixed_edit_sequences_keep_grapheme_and_viewport_invariants() {
        let fragments = ["a", "界", "👩‍💻", "\u{301}", "🇺", "🇸", "\n", "\t", "\u{200d}"];
        let mut seed = 0x1234_5678_u64;
        let mut editor = Editor::new();
        for _ in 0..1000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            match (seed >> 32) % 12 {
                0..=2 => editor
                    .insert(fragments[(seed as usize) % fragments.len()])
                    .unwrap(),
                3 => editor.left(),
                4 => editor.right(),
                5 => editor.backspace(),
                6 => editor.delete(),
                7 => editor.home(),
                8 => editor.end(),
                9 => editor.up(),
                10 => editor.down(),
                _ => {
                    let text = editor.text().to_owned();
                    editor.record_history(&text);
                    editor.history_previous();
                    editor.history_next();
                }
            }
            assert!(editor.cursor <= editor.text.len());
            assert!(
                editor.cursor == editor.text.len()
                    || editor
                        .text
                        .grapheme_indices(true)
                        .any(|(offset, _)| offset == editor.cursor)
            );
            for width in 1..=7 {
                let view = editor.display(width, 3);
                assert!(!view.lines.is_empty() && view.lines.len() <= 3);
                assert!(view.cursor.0 < width && view.cursor.1 < 3);
                assert!(
                    view.lines
                        .iter()
                        .all(|line| line.width() <= usize::from(width))
                );
                // Only a cursor that ends its line takes the extra column.
                let view = editor.display_with_cursor_column(width, 3);
                assert!(!view.lines.is_empty() && view.lines.len() <= 3);
                assert!(view.cursor.0 <= width && view.cursor.1 < 3);
                assert!(
                    view.cursor.0 < width
                        || matches!(
                            editor.text.as_bytes().get(editor.cursor),
                            None | Some(b'\n')
                        )
                );
                assert!(
                    view.lines
                        .iter()
                        .all(|line| line.width() <= usize::from(width))
                );
            }
        }
    }
}
