//! Bounded plain-text editing. Byte offsets always refer to grapheme boundaries.

use quip_types::{QueuedDraftId, QueuedInput, SessionId};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    fmt,
    ops::Range,
};
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};
use unicode_width::UnicodeWidthStr;

pub(crate) const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_HISTORY_ENTRIES: usize = 100;
pub(crate) const MAX_HISTORY_BYTES: usize = 8 * 1024 * 1024;
const TAB_STOP: usize = 4;
const MAX_RENDER_GRAPHEME_BYTES: usize = 1024;
const CHECKPOINT_STRIDE: usize = 4096;
const MAX_EDIT_RECORDS: usize = 100;
const MAX_EDIT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EditError {
    TooLong,
    Protected,
}

impl fmt::Display for EditError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Self::Protected {
            return formatter.write_str("Secret input discarded.");
        }
        formatter.write_str("input exceeds the 4 MiB editor limit")
    }
}

impl std::error::Error for EditError {}

/// Taking text out of the queue does not turn it into an editor command.
/// Only a draft still held by the daemon may consume a queue entry on send.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum QueuedText {
    Borrowed(QueuedDraftId),
    Literal,
    Template,
}

impl QueuedText {
    pub(crate) fn id(self) -> Option<QueuedDraftId> {
        match self {
            Self::Borrowed(id) => Some(id),
            Self::Literal | Self::Template => None,
        }
    }

    pub(crate) fn restored(items: &[QueuedInput], draft: &str) -> Self {
        // A combined draft may contain literal messages. Never pass them
        // to a template or skill as arguments.
        if draft.trim().is_empty() && matches!(items, [item] if item.expanded.is_some()) {
            Self::Template
        } else {
            Self::Literal
        }
    }
}

#[derive(Clone, Debug)]
struct HistoryEntry {
    text: String,
    queued: Option<QueuedText>,
    // Displaced drafts stay private to their chat even after recall.
    owner: Option<SessionId>,
    unclaimed: bool,
}

fn fresh_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut id = NEXT.load(Ordering::Relaxed);
    loop {
        let next = id.checked_add(1).expect("editor identity exhausted");
        match NEXT.compare_exchange_weak(id, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return id,
            Err(current) => id = current,
        }
    }
}

// A clone can retain public text, history and the revision, but must
// never inherit authority over the original editor's secret bindings.
#[cfg(any(test, feature = "native-secrets"))]
#[derive(Debug)]
struct Instance(u64);

#[cfg(any(test, feature = "native-secrets"))]
impl Default for Instance {
    fn default() -> Self {
        Self(fresh_id())
    }
}

#[cfg(any(test, feature = "native-secrets"))]
impl Clone for Instance {
    fn clone(&self) -> Self {
        Self::default()
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Editor {
    #[cfg(any(test, feature = "native-secrets"))]
    instance: Instance,
    /// Distinguish a new public edit even when it replaces a label with
    /// identical text. Undo and recalled text cannot restore authority.
    pub(crate) revision: u64,
    text: String,
    cursor: usize,
    preferred_column: Option<usize>,
    history: VecDeque<HistoryEntry>,
    history_bytes: usize,
    history_index: Option<usize>,
    history_session: Option<SessionId>,
    // The queue entry belongs to this draft only. Recalling history,
    // submitting or clearing the editor must not tag an unrelated prompt.
    pub(crate) queued: Option<QueuedText>,
    draft: Option<(String, usize, Option<QueuedText>)>,
    layout: RefCell<LayoutCache>,
    edits: EditHistory,
    /// The other end of a mouse selection, whose moving end is the cursor.
    anchor: Option<usize>,
    // A delayed clipboard reply must never cut a newer selection, even
    // if it happens to cover the same bytes.
    selection_epoch: u64,
    /// The first byte of the view's top row, which a mouse gesture fixed so the text under the
    /// pointer stays put. The view keeps it while the cursor stays in the window.
    pin: Cell<Option<usize>>,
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
    queued: Option<QueuedText>,
    start: usize,
    inserted: usize,
    removed: String,
    cursor: usize,
}

#[derive(Clone, Debug, Default)]
struct EditHistory {
    undo: VecDeque<UndoEdit>,
    undo_bytes: usize,
    kills: VecDeque<HistoryEntry>,
    kill_bytes: usize,
    last: LastEdit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EditorView {
    pub lines: Vec<String>,
    /// Source grapheme byte and rendered byte span for protected highlighting.
    /// Empty unless the caller requested a map.
    #[cfg(any(test, feature = "native-secrets"))]
    pub source: Vec<Vec<(usize, Range<usize>)>>,
    /// Zero-based display coordinates within `lines`, in terminal cells.
    pub cursor: (u16, u16),
    /// The cells of a mouse selection, as a row of `lines` and a range of its columns.
    pub selected: Vec<(u16, Range<u16>)>,
}

/// Where a click on the view landed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Hit {
    /// The cursor position before the grapheme drawn under the pointer, or the row's end.
    pub byte: usize,
    /// The pointer was past the end of its row's text.
    pub past_end: bool,
}

impl Editor {
    #[cfg(any(test, feature = "native-secrets"))]
    pub(crate) fn identity(&self) -> u64 {
        self.instance.0
    }

    fn revised(&mut self) {
        self.revision = fresh_id();
    }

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

    /// The mouse selection, when it covers any text.
    pub fn selection(&self) -> Option<Range<usize>> {
        let anchor = self.anchor?;
        let range = anchor.min(self.cursor)..anchor.max(self.cursor);
        (!range.is_empty()).then_some(range)
    }

    pub fn selection_epoch(&self) -> Option<u64> {
        self.selection().map(|_| self.selection_epoch)
    }

    /// Extend from the original anchor even when crossing it.
    pub fn extend_selection(&mut self, movement: fn(&mut Self)) {
        let anchor = self.anchor.unwrap_or(self.cursor);
        movement(self);
        self.select(anchor, self.cursor);
    }

    /// The selected text, if any.
    pub fn selected_text(&self) -> Option<&str> {
        self.selection().map(|range| &self.text[range])
    }

    /// Select from `anchor` to `cursor`, which is where the cursor goes. Both are held to
    /// grapheme boundaries.
    pub fn select(&mut self, anchor: usize, cursor: usize) {
        self.selection_epoch = fresh_id();
        self.cursor = next_boundary(&self.text, cursor.min(self.text.len()));
        self.anchor = Some(next_boundary(&self.text, anchor.min(self.text.len())));
        self.preferred_column = None;
        self.edits.last = LastEdit::Other;
    }

    pub fn clear_selection(&mut self) {
        self.anchor = None;
    }

    fn check_edit(&self, range: Range<usize>, text: &str) -> Result<(), EditError> {
        if crate::terminal::markers::marked_edit(
            &self.text[..range.start],
            text,
            &self.text[range.end..],
        ) {
            return Err(EditError::Protected);
        }
        Ok(())
    }

    pub(crate) fn check_insertion(&self, text: &str) -> Result<(), EditError> {
        self.check_edit(self.selection().unwrap_or(self.cursor..self.cursor), text)
    }

    /// The range a typed or pasted text replaces: the selection, or the cursor.
    fn target(&mut self) -> Range<usize> {
        let range = self.selection().unwrap_or(self.cursor..self.cursor);
        self.anchor = None;
        range
    }

    /// Kill the selection onto the kill ring, as a kill key does with a selection. Returns
    /// whether there was one.
    fn kill_selection(&mut self) -> bool {
        let Some(range) = self.selection() else {
            self.anchor = None;
            return false;
        };
        if self.check_edit(range.clone(), "").is_err() {
            return true;
        }
        self.anchor = None;
        // The selection is a kill of its own, not more of the last one.
        self.edits.last = LastEdit::Other;
        self.kill(range.start, range.end, false);
        true
    }

    /// Delete the selection, if there is one. Returns whether there was.
    fn delete_selection(&mut self) -> bool {
        let Some(range) = self.selection() else {
            self.anchor = None;
            return false;
        };
        if self.check_edit(range.clone(), "").is_err() {
            return true;
        }
        self.anchor = None;
        self.replace(range.start, range.end, "", false);
        self.edits.last = LastEdit::Other;
        true
    }

    /// Rejects overflow without changing the text, selection, or history draft. A selection
    /// is replaced.
    pub fn insert(&mut self, text: &str) -> Result<(), EditError> {
        let removed = self.selection().map_or(0, |range| range.len());
        self.check_insertion(text)?;
        let normalized = normalize(text, MAX_INPUT_BYTES - (self.text.len() - removed))?;
        if normalized.is_empty() {
            return Ok(());
        }
        let target = self.target();
        self.replace(target.start, target.end, &normalized, false);
        self.edits.last = LastEdit::Other;
        Ok(())
    }

    pub fn type_character(&mut self, ch: char) -> Result<(), EditError> {
        let mut encoded = [0; 4];
        let removed = self.selection().map_or(0, |range| range.len());
        let character = ch.encode_utf8(&mut encoded);
        self.check_insertion(character)?;
        let normalized = normalize(character, MAX_INPUT_BYTES - (self.text.len() - removed))?;
        if normalized.is_empty() {
            return Ok(());
        }
        let target = self.target();
        let merge = target.is_empty() && self.edits.last == LastEdit::Typing && !ch.is_whitespace();
        self.replace(target.start, target.end, &normalized, merge);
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
        self.check_edit(start..end, value)?;
        let normalized = normalize(value, free)?;
        self.anchor = None;
        self.replace(start, end, &normalized, false);
        if inside_quote && !normalized.is_empty() {
            self.cursor = next_boundary(&self.text, start + normalized.len() - 1);
        }
        self.edits.last = LastEdit::Other;
        Ok(())
    }

    pub fn set_text(&mut self, text: &str) -> Result<(), EditError> {
        self.set_draft(text, None)
    }

    pub(crate) fn set_draft(
        &mut self,
        text: &str,
        queued: Option<QueuedText>,
    ) -> Result<(), EditError> {
        let normalized = normalize(text, MAX_INPUT_BYTES)?;
        self.anchor = None;
        self.pin.set(None);
        self.revised();
        self.layout.get_mut().clear();
        self.leave_history();
        self.reset_undo();
        self.cursor = normalized.len();
        self.text = normalized;
        self.queued = queued.filter(|_| !self.text.is_empty());
        self.preferred_column = None;
        Ok(())
    }

    pub fn take(&mut self) -> String {
        self.anchor = None;
        self.pin.set(None);
        self.revised();
        self.layout.get_mut().clear();
        self.leave_history();
        self.reset_undo();
        self.cursor = 0;
        self.preferred_column = None;
        self.queued = None;
        std::mem::take(&mut self.text)
    }

    pub fn left(&mut self) {
        self.anchor = None;
        self.cursor = self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(offset, _)| offset);
        self.preferred_column = None;
        self.edits.last = LastEdit::Other;
    }

    pub fn right(&mut self) {
        self.anchor = None;
        self.cursor += self.text[self.cursor..]
            .graphemes(true)
            .next()
            .map_or(0, str::len);
        self.preferred_column = None;
        self.edits.last = LastEdit::Other;
    }

    pub fn backspace(&mut self) {
        if self.delete_selection() {
            return;
        }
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
        if self.delete_selection() {
            return;
        }
        let Some(grapheme) = self.text[self.cursor..].graphemes(true).next() else {
            return;
        };
        let end = self.cursor + grapheme.len();
        self.replace(self.cursor, end, "", false);
        self.edits.last = LastEdit::Other;
    }

    /// Move to the beginning of the current logical line.
    pub fn home(&mut self) {
        self.anchor = None;
        self.cursor = line_start(&self.text, self.cursor);
        self.preferred_column = None;
        self.edits.last = LastEdit::Other;
    }

    /// Move to the end of the current logical line.
    pub fn end(&mut self) {
        self.anchor = None;
        self.cursor = line_end(&self.text, self.cursor);
        self.preferred_column = None;
        self.edits.last = LastEdit::Other;
    }

    pub fn word_left(&mut self) {
        self.anchor = None;
        self.cursor = word_left(&self.text, self.cursor);
        self.preferred_column = None;
        self.edits.last = LastEdit::Other;
    }

    pub fn word_right(&mut self) {
        self.anchor = None;
        self.cursor = word_right(&self.text, self.cursor);
        self.preferred_column = None;
        self.edits.last = LastEdit::Other;
    }

    pub fn kill_word_left(&mut self) {
        if self.kill_selection() {
            return;
        }
        self.kill(word_left(&self.text, self.cursor), self.cursor, true);
    }

    pub fn kill_word_right(&mut self) {
        if self.kill_selection() {
            return;
        }
        self.kill(self.cursor, word_right(&self.text, self.cursor), false);
    }

    pub fn kill_to_start(&mut self) {
        if self.kill_selection() {
            return;
        }
        let start = line_start(&self.text, self.cursor);
        let start = if start == self.cursor {
            start.saturating_sub(1)
        } else {
            start
        };
        self.kill(start, self.cursor, true);
    }

    pub fn kill_to_end(&mut self) {
        if self.kill_selection() {
            return;
        }
        let end = line_end(&self.text, self.cursor);
        let end = if end == self.cursor {
            (end + 1).min(self.text.len())
        } else {
            end
        };
        self.kill(self.cursor, end, false);
    }

    pub fn clear(&mut self) {
        self.anchor = None;
        if self.text.is_empty() {
            return;
        }
        self.replace(0, self.text.len(), "", false);
        self.edits.last = LastEdit::Other;
    }

    pub fn undo(&mut self) {
        self.anchor = None;
        let Some(edit) = self.edits.undo.pop_back() else {
            return;
        };
        self.edits.undo_bytes -= edit.removed.len();
        self.leave_history();
        self.text
            .replace_range(edit.start..edit.start + edit.inserted, &edit.removed);
        self.invalidate_edit(edit.start);
        self.queued = edit.queued;
        self.cursor = edit.cursor;
        self.preferred_column = None;
        self.edits.last = LastEdit::Other;
    }

    /// Insert the last kill, in place of the selection as a paste goes.
    pub fn yank(&mut self) -> Result<(), EditError> {
        let Some(entry) = self.edits.kills.back() else {
            self.anchor = None;
            return Ok(());
        };
        let removed = self.selection().map_or(0, |range| range.len());
        if self.text.len() - removed + entry.text.len() > MAX_INPUT_BYTES {
            return Err(EditError::TooLong);
        }
        self.check_insertion(&entry.text)?;
        let HistoryEntry { text, queued, .. } = entry.clone();
        let target = self.target();
        let start = target.start;
        self.replace(start, target.end, &text, false);
        self.queued = self.queued.or(queued);
        self.edits.last = LastEdit::Yank {
            start,
            end: start + text.len(),
        };
        Ok(())
    }

    pub fn yank_pop(&mut self) -> Result<(), EditError> {
        self.anchor = None;
        let LastEdit::Yank { start, end } = self.edits.last else {
            return Ok(());
        };
        if self.edits.kills.len() < 2 {
            return Ok(());
        }
        let next = &self.edits.kills[self.edits.kills.len() - 2];
        if self.text.len() - (end - start) + next.text.len() > MAX_INPUT_BYTES {
            return Err(EditError::TooLong);
        }
        self.check_edit(start..end, &next.text)?;
        let HistoryEntry { text, queued, .. } = next.clone();
        self.edits.kills.rotate_right(1);
        self.replace(start, end, &text, false);
        self.queued = self.queued.or(queued);
        self.edits.last = LastEdit::Yank {
            start,
            end: start + text.len(),
        };
        Ok(())
    }

    pub fn jump(&mut self, ch: char, forward: bool) {
        self.anchor = None;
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
        {
            if self.check_edit(start..end, "").is_err() {
                return;
            }
            if self.edits.last == LastEdit::Kill
                && let Some(previous) = self.edits.kills.back()
            {
                let killed = &self.text[start..end];
                let (left, right) = if prepend {
                    (killed, previous.text.as_str())
                } else {
                    (previous.text.as_str(), killed)
                };
                if crate::terminal::markers::marked_edit(left, "", right) {
                    return;
                }
            }
        }
        let killed = self.text[start..end].to_owned();
        self.edits.kill_bytes += killed.len();
        if self.edits.last == LastEdit::Kill
            && let Some(previous) = self.edits.kills.back_mut()
        {
            if prepend {
                previous.text.insert_str(0, &killed);
            } else {
                previous.text.push_str(&killed);
            }
        } else {
            self.edits.kills.push_back(HistoryEntry {
                text: killed,
                queued: self.queued.map(|_| QueuedText::Literal),
                owner: None,
                unclaimed: false,
            });
        }
        while self.edits.kills.len() > MAX_EDIT_RECORDS || self.edits.kill_bytes > MAX_EDIT_BYTES {
            if let Some(removed) = self.edits.kills.pop_front() {
                self.edits.kill_bytes -= removed.text.len();
            }
        }
        self.replace(start, end, "", false);
        self.edits.last = LastEdit::Kill;
    }

    fn replace(&mut self, start: usize, end: usize, value: &str, coalesce: bool) {
        // Forward and backward deletion can also form a marker.
        if value.is_empty() && self.check_edit(start..end, value).is_err() {
            return;
        }
        self.leave_history();
        // An edit above the window's top row moves the text under it.
        if self.pin.get().is_some_and(|pin| start < pin) {
            self.pin.set(None);
        }
        let removed = self.text[start..end].to_owned();
        if coalesce
            && let Some(last) = self.edits.undo.back_mut()
            && start == last.start + last.inserted
        {
            last.inserted += value.len();
        } else {
            self.edits.undo_bytes += removed.len();
            self.edits.undo.push_back(UndoEdit {
                queued: self.queued,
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
        if self.text.is_empty() {
            self.queued = None;
        }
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
        self.anchor = None;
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
        self.anchor = None;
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
        self.anchor = None;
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
        self.anchor = None;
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
        self.anchor = None;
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
            position.advance(grapheme, width, |_, _, _| {});
        }
        let Some(selected) = selected else {
            return false;
        };
        self.cursor = selected;
        self.preferred_column = Some(desired);
        self.edits.last = LastEdit::Other;
        true
    }

    pub(crate) fn take_prompt(&mut self, queued: Option<QueuedText>) -> String {
        // Recalling a submitted draft can never consume the same entry again.
        let history = match queued {
            Some(QueuedText::Borrowed(_)) => Some(QueuedText::Literal),
            other => other,
        };
        let text = self.take();
        self.record_prompt(&text, history);
        text
    }

    pub fn record_history(&mut self, text: &str) {
        self.record_prompt(text, None);
    }

    /// Move a recalled command to the end without leaving history. Navigation
    /// still needs the edit behind it, including its queue binding. An edit
    /// to the command itself already ended recall.
    pub(crate) fn record_command(&mut self, text: &str) {
        if let Some(index) = self.history_index
            && self.text == text
            && let Some(entry) = self.history.remove(index)
        {
            self.history.push_back(entry);
            self.history_index = self.history.len().checked_sub(1);
        } else {
            self.record_history(text);
        }
    }

    /// Consume only the local command. If Up supplied it, restore the
    /// previous edit just as Down would, with its cursor and queue binding.
    pub(crate) fn finish_command(&mut self) {
        if self.history_index.is_some() {
            self.show_later_entry(self.history.len());
        } else {
            self.take();
        }
    }

    pub(crate) fn bind_history(&mut self, session: SessionId) {
        self.history_session = Some(session);
    }

    /// A confirmed move or first save keeps the same chat under a new ID.
    pub(crate) fn rebind_drafts(&mut self, preview: SessionId, saved: SessionId) {
        for entry in &mut self.history {
            if entry.owner == Some(preview) {
                entry.owner = Some(saved);
            }
        }
    }

    /// Keep only unclaimed edits from surviving chats. Drop the current
    /// input, selection, undo and kill buffers, and ordinary prompt history.
    pub(crate) fn reset_keeping_unsent(&mut self) {
        let mut history = std::mem::take(&mut self.history);
        history.retain(|entry| entry.unclaimed);
        *self = Self {
            history_bytes: history.iter().map(|entry| entry.text.len()).sum(),
            history,
            ..Self::default()
        };
    }

    pub(crate) fn forget_drafts(&mut self, session: SessionId) {
        // Deleting an inactive chat may shift the current history index.
        if let Some(index) = self.history_index {
            self.history_index = Some(
                self.history
                    .iter()
                    .take(index)
                    .filter(|entry| entry.owner != Some(session))
                    .count(),
            );
        }
        self.history.retain(|entry| entry.owner != Some(session));
        self.history_bytes = self.history.iter().map(|entry| entry.text.len()).sum();
    }

    pub(crate) fn remember_unsent(
        &mut self,
        session: SessionId,
        text: &str,
        queued: Option<QueuedText>,
    ) {
        self.history_session.get_or_insert(session);
        self.record_entry(text, queued, Some(session), true);
    }

    pub(crate) fn unsent(&self) -> impl Iterator<Item = (SessionId, &str, Option<QueuedText>)> {
        self.history
            .iter()
            .filter(|entry| entry.unclaimed)
            .filter_map(|entry| Some((entry.owner?, entry.text.as_str(), entry.queued)))
    }

    pub(crate) fn unsent_for(
        &self,
        session: SessionId,
    ) -> impl Iterator<Item = (&str, Option<QueuedText>)> {
        self.unsent()
            .filter(move |(owner, ..)| *owner == session)
            .map(|(_, text, queued)| (text, queued))
    }

    /// A refusal or queue reply can arrive while Up hides the next draft.
    /// Keep the recalled entry last so Down still returns to that edit and
    /// Up reaches the recovered prompt with its own dispatch rules.
    pub(crate) fn record_recovered(&mut self, text: &str, queued: Option<QueuedText>) {
        let draft = self.draft.take();
        let owner = self
            .history_index
            .and_then(|index| self.history[index].owner);
        self.record_prompt(text, queued);
        if let Some(draft) = draft {
            self.push_history(self.text.clone(), self.queued, owner, false);
            self.history_index = self.history.len().checked_sub(1);
            self.draft = Some(draft);
        }
    }

    pub(crate) fn record_prompt(&mut self, text: &str, queued: Option<QueuedText>) {
        self.record_entry(text, queued, None, false);
    }

    pub(crate) fn record_recalled(
        &mut self,
        session: SessionId,
        text: &str,
        queued: Option<QueuedText>,
    ) {
        self.record_entry(text, queued, Some(session), false);
    }

    fn record_entry(
        &mut self,
        text: &str,
        queued: Option<QueuedText>,
        owner: Option<SessionId>,
        unclaimed: bool,
    ) {
        let Ok(text) = normalize(text, MAX_INPUT_BYTES) else {
            return;
        };
        if text.trim().is_empty() {
            return;
        }
        self.push_history(text, queued, owner, unclaimed);
    }

    fn push_history(
        &mut self,
        mut text: String,
        queued: Option<QueuedText>,
        owner: Option<SessionId>,
        unclaimed: bool,
    ) {
        if crate::terminal::markers::marked(&text) {
            return;
        }
        // A command and a literal message may have the same spelling. Keep
        // both so recalling one never gives it the other's dispatch rules.
        let same = |entry: &HistoryEntry| {
            entry.text == text && entry.queued == queued && entry.owner == owner
        };
        if let Some(last) = self.history.back_mut()
            && same(last)
        {
            last.unclaimed = unclaimed;
            return;
        }
        self.leave_history();
        if let Some(index) = self.history.iter().position(same) {
            self.history.remove(index);
            self.history_bytes -= text.len();
        }
        // Control-heavy input can normalize to a tiny entry. Do not retain the
        // raw paste's allocation for every history slot.
        text.shrink_to_fit();
        self.history_bytes += text.len();
        self.history.push_back(HistoryEntry {
            text,
            queued,
            owner,
            unclaimed,
        });
        while self.history.len() > MAX_HISTORY_ENTRIES || self.history_bytes > MAX_HISTORY_BYTES {
            if let Some(removed) = self.history.pop_front() {
                self.history_bytes -= removed.text.len();
            }
        }
    }

    /// The unsent draft restored by Down after browsing input history.
    pub(crate) fn history_draft(&self) -> Option<&(String, usize, Option<QueuedText>)> {
        self.draft.as_ref()
    }

    /// An unfinished edit behind Up takes precedence when switching chats
    /// or restoring the queue. With no edit, keep the recalled prompt.
    pub(crate) fn unfinished_draft(&self) -> (&str, Option<QueuedText>) {
        match self.history_draft() {
            Some((draft, _, source)) if !draft.is_empty() => (draft, *source),
            _ => (self.text(), self.queued),
        }
    }

    pub fn history_previous(&mut self) {
        self.anchor = None;
        let end = self.history_index.unwrap_or(self.history.len());
        let Some(index) = (0..end).rfind(|&i| self.visible_in_history(i)) else {
            return;
        };
        if self.history_index.is_none() {
            self.draft = Some((self.text.clone(), self.cursor, self.queued.take()));
        }
        self.reset_undo();
        self.history[index].unclaimed = false;
        self.text.clone_from(&self.history[index].text);
        self.queued = self.history[index].queued;
        self.revised();
        self.layout.get_mut().clear();
        self.pin.set(None);
        self.cursor = 0;
        self.history_index = Some(index);
        self.preferred_column = None;
    }

    /// Cancelling a recalled command returns to the draft behind it.
    pub(crate) fn cancel_recall_or_clear(&mut self) {
        if self.history_index.is_some() {
            self.show_later_entry(self.history.len());
        } else {
            self.clear();
        }
    }

    pub fn history_next(&mut self) {
        if let Some(index) = self.history_index {
            let next = (index + 1..self.history.len())
                .find(|&i| self.visible_in_history(i))
                .unwrap_or(self.history.len());
            self.show_later_entry(next);
        } else {
            self.anchor = None;
        }
    }

    fn visible_in_history(&self, index: usize) -> bool {
        let owner = self.history[index].owner;
        owner.is_none() || owner == self.history_session
    }

    fn show_later_entry(&mut self, index: usize) {
        self.anchor = None;
        self.reset_undo();
        self.revised();
        self.layout.get_mut().clear();
        self.pin.set(None);
        if index < self.history.len() {
            self.history_index = Some(index);
            self.history[index].unclaimed = false;
            self.text.clone_from(&self.history[index].text);
            self.queued = self.history[index].queued;
            self.cursor = self.text.len();
        } else {
            let (text, cursor, queued) = self.draft.take().unwrap_or_default();
            self.queued = queued;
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
        self.view::<false>(width, height, false)
    }

    /// [`Editor::display`] for a caller that keeps one more column after
    /// `width` for the cursor, as the upstream editor keeps its right padding or a
    /// reserved last column. A cursor at the end of a line that exactly
    /// fills `width` stands in that column, at `width`, instead of opening
    /// a row, and the arrow keys treat it as on that row, as the upstream
    /// `layoutText` and visual line map do.
    pub fn display_with_cursor_column(&self, width: u16, height: u16) -> EditorView {
        self.view::<false>(width, height, true)
    }

    /// Include the source of each visible fragment for protected highlighting.
    #[cfg(any(test, feature = "native-secrets"))]
    pub(crate) fn display_with_source(
        &self,
        width: u16,
        height: u16,
        cursor_column: bool,
    ) -> EditorView {
        self.view::<true>(width, height, cursor_column)
    }

    fn view<const MAP_SOURCE: bool>(
        &self,
        width: u16,
        height: u16,
        cursor_column: bool,
    ) -> EditorView {
        if width == 0 || height == 0 {
            return EditorView {
                lines: Vec::new(),
                #[cfg(any(test, feature = "native-secrets"))]
                source: Vec::new(),
                cursor: (0, 0),
                selected: Vec::new(),
            };
        }
        let width = usize::from(width);
        let height = usize::from(height);
        let mut cache = self.layout.borrow_mut();
        let (cursor, start) = self.window(&mut cache, width, height, cursor_column);
        let stop = start + height;
        let selection = self.selection();
        // Start before the requested row, so a checkpoint in its middle cannot
        // omit the row's leading cells.
        let checkpoint = cache.points.partition_point(|point| point.row < start);
        let mut position = cache.points[checkpoint.saturating_sub(1)];
        let mut lines = Vec::<String>::new();
        #[cfg(any(test, feature = "native-secrets"))]
        let mut source = Vec::new();
        let mut selected = Vec::<(u16, Range<u16>)>::new();
        while position.byte < self.text.len() {
            if position.cursor(width).0 >= stop {
                break;
            }
            let byte = position.byte;
            let grapheme = cache.grapheme(&self.text, byte);
            position.advance(grapheme, width, |row, fragment, cells| {
                if (start..stop).contains(&row) {
                    let index = row - start;
                    while lines.len() <= index {
                        lines.push(String::new());
                        #[cfg(any(test, feature = "native-secrets"))]
                        if MAP_SOURCE {
                            source.push(Vec::new());
                        }
                    }
                    #[cfg(any(test, feature = "native-secrets"))]
                    if MAP_SOURCE {
                        let from = lines[index].len();
                        source[index].push((byte, from..from + fragment.len()));
                    }
                    lines[index].push_str(fragment);
                    if selection
                        .as_ref()
                        .is_some_and(|range| range.contains(&byte))
                        && !cells.is_empty()
                    {
                        let row = index as u16;
                        let from = cells.start as u16;
                        let end = cells.end as u16;
                        match selected.last_mut() {
                            Some((last, cells)) if *last == row && cells.end == from => {
                                cells.end = end;
                            }
                            _ => selected.push((row, from..end)),
                        }
                    }
                }
            });
        }
        let rows = position.place(&self.text, width, cursor_column).0 + 1;
        while lines.len() < (rows.saturating_sub(start)).min(height) {
            lines.push(String::new());
            #[cfg(any(test, feature = "native-secrets"))]
            if MAP_SOURCE {
                source.push(Vec::new());
            }
        }
        EditorView {
            lines,
            #[cfg(any(test, feature = "native-secrets"))]
            source,
            cursor: (cursor.1 as u16, (cursor.0 - start) as u16),
            selected,
        }
    }

    /// Lay out the rows around the cursor and return where the cursor is drawn and the first
    /// row of the window. The window ends at the cursor's row, unless a mouse gesture pinned
    /// its top row and the cursor is still inside it.
    fn window(
        &self,
        cache: &mut LayoutCache,
        width: usize,
        height: usize,
        cursor_column: bool,
    ) -> ((usize, usize), usize) {
        cache.cursor_column = cursor_column;
        let pin = self
            .pin
            .get()
            .filter(|&pin| pin <= self.text.len() && self.text.is_char_boundary(pin));
        // A cursor that left a pinned window upward scrolls it by the fewest rows: the
        // cursor's row becomes its top.
        let above = pin.is_some_and(|pin| pin > self.cursor);
        let pin = pin.filter(|_| !above);
        let low = pin.unwrap_or(self.cursor);
        let restart =
            cache.width != width || cache.points.first().is_none_or(|point| point.byte > low);
        if restart {
            cache.reset(width, logical_window_start(&self.text, low, height));
        } else if cache
            .points
            .last()
            .is_some_and(|point| self.cursor.saturating_sub(point.byte) > CHECKPOINT_STRIDE * 4)
        {
            let local_start = logical_window_start(&self.text, low, height);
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
            let local_start = logical_window_start(&self.text, low, height);
            if local_start < cache.points[0].byte {
                cache.reset(width, local_start);
                cursor =
                    cache
                        .locate(&self.text, self.cursor)
                        .place(&self.text, width, cursor_column);
            }
        }
        let start = cursor.0.saturating_sub(height - 1);
        if above {
            self.pin.set(Some(self.row_start(cache, width, cursor.0)));
            return (cursor, cursor.0);
        }
        let pinned = pin
            .filter(|&pin| pin >= cache.points[0].byte)
            .map(|pin| cache.locate(&self.text, pin).cursor(width).0)
            .filter(|&row| row <= cursor.0 && cursor.0 < row + height);
        if pinned.is_none() {
            self.pin.set(None);
        }
        (cursor, pinned.unwrap_or(start))
    }

    /// The first byte drawn on `row`, or the end of the text below the last row.
    fn row_start(&self, cache: &mut LayoutCache, width: usize, row: usize) -> usize {
        let checkpoint = cache.points.partition_point(|point| point.row < row);
        let mut position = cache.points[checkpoint.saturating_sub(1)];
        while position.byte < self.text.len() && position.cursor(width).0 < row {
            let grapheme = cache.grapheme(&self.text, position.byte);
            position.advance(grapheme, width, |_, _, _| {});
        }
        position.byte
    }

    /// Move the cursor to cell (`row`, `column`) of the view [`Editor::display`] (or
    /// [`Editor::display_with_cursor_column`] when `cursor_column` is set) draws `width` by
    /// `height`. The cursor goes before the grapheme drawn there, a wide one from either of
    /// its cells, or to the end of the row past its text. A `row` above or below the window
    /// takes the row next to it and scrolls the window by one row. The window keeps its rows
    /// otherwise, so the text under the pointer stays put. With `extend`, a selection runs
    /// from the cursor's old place, or the anchor it already has, to the new one.
    pub fn click(
        &mut self,
        (width, height, cursor_column): (u16, u16, bool),
        row: i32,
        column: u16,
        extend: bool,
    ) -> Hit {
        if width == 0 || height == 0 {
            return Hit {
                byte: self.cursor,
                past_end: true,
            };
        }
        let (width, height) = (usize::from(width), usize::from(height));
        let column = usize::from(column);
        let anchor = if extend {
            Some(self.anchor.unwrap_or(self.cursor))
        } else {
            None
        };
        let cache = self.layout.get_mut();
        let mut cache = std::mem::take(cache);
        let (_, start) = self.window(&mut cache, width, height, cursor_column);
        let target = if row < 0 {
            start.saturating_sub(1)
        } else if row as usize >= height {
            start + height
        } else {
            start + row as usize
        };
        // The grapheme drawn in the cell, from any of its cells; past the row's text, as the
        // arrow keys pick a column, the last position on the row at or before it.
        let checkpoint = cache.points.partition_point(|point| point.row < target);
        let mut position = cache.points[checkpoint.saturating_sub(1)];
        let mut exact = None;
        let mut hit = None;
        // The column after the row's last grapheme.
        let mut row_end = 0;
        loop {
            let (line, at) = position.place(&self.text, width, cursor_column);
            if line > target {
                break;
            }
            if line == target && (at <= column || hit.is_none()) {
                hit = Some(position.byte);
            }
            let Some(grapheme) = (position.byte < self.text.len())
                .then(|| cache.grapheme(&self.text, position.byte))
            else {
                break;
            };
            // Hit the same cells that rendering and selection use, even
            // when a tab spans more than two narrow rows.
            let byte = position.byte;
            position.advance(grapheme, width, |row, _, cells| {
                if row == target {
                    if cells.contains(&column) {
                        exact = Some(byte);
                    }
                    row_end = row_end.max(cells.end);
                }
            });
            if exact.is_some() {
                break;
            }
        }
        // Below the last row: the end of the text.
        let byte = exact.or(hit).unwrap_or(self.text.len());
        let past_end = exact.is_none() && (hit.is_none() || column >= row_end);
        // A row outside the window scrolls it by one.
        let top = if target < start {
            target
        } else if target >= start + height {
            target + 1 - height
        } else {
            start
        };
        let pin = self.row_start(&mut cache, width, top);
        *self.layout.get_mut() = cache;
        self.pin.set(Some(pin.min(byte)));
        self.cursor = byte;
        self.selection_epoch = fresh_id();
        self.anchor = anchor;
        self.preferred_column = None;
        self.edits.last = LastEdit::Other;
        Hit { byte, past_end }
    }

    fn leave_history(&mut self) {
        self.history_index = None;
        self.draft = None;
    }

    fn invalidate_edit(&mut self, offset: usize) {
        self.revised();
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

    /// Measure a non-tab glyph once. Zero-width clusters need a separate
    /// dotted circle, which occupies one cell in both rendering and hit testing.
    fn glyph(grapheme: &str, width: usize) -> (&str, usize) {
        if grapheme.len() <= MAX_RENDER_GRAPHEME_BYTES {
            let cells = grapheme.width();
            if cells <= width {
                return (grapheme, cells);
            }
        }
        ("�", 1)
    }

    /// Share measured cells with rendering, selection and mouse hit testing.
    fn advance(
        &mut self,
        grapheme: &str,
        width: usize,
        mut write: impl FnMut(usize, &str, Range<usize>),
    ) {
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
                write(self.row, " ", self.column..self.column + 1);
                self.column += 1;
            }
            return;
        }
        let (rendered, cells) = Self::glyph(grapheme, width);
        if self.column + cells.max(1) > width {
            self.row += 1;
            self.column = 0;
        }
        if cells == 0 {
            // An isolated combining cluster must not modify a border cell.
            write(self.row, "◌", self.column..self.column + 1);
            self.column += 1;
        }
        write(self.row, rendered, self.column..self.column + cells);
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
            position.advance(grapheme, self.width, |_, _, _| {});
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

pub(crate) fn normalize(input: &str, limit: usize) -> Result<String, EditError> {
    // Bound work even for an enormous paste made entirely of discarded controls.
    if input.len() > MAX_INPUT_BYTES * 4 {
        return Err(EditError::TooLong);
    }
    if crate::terminal::markers::marked_edit("", input, "") {
        return Err(EditError::Protected);
    }
    let mut output = String::with_capacity(input.len().min(limit));
    for character in quip_runtime::prompt::markers::normalized_characters(input) {
        if output.len() + character.len_utf8() > limit {
            return Err(EditError::TooLong);
        }
        output.push(character);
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
    fn history_deduplicates_only_entries_with_the_same_dispatch_rules() {
        let mut editor = Editor::new();
        let text = "/example";
        editor.record_history(text);
        editor.record_prompt(text, Some(QueuedText::Literal));
        editor.record_prompt(text, Some(QueuedText::Template));
        editor.record_prompt(text, Some(QueuedText::Literal));
        editor.record_prompt(text, Some(QueuedText::Literal));
        assert_eq!(editor.history_bytes, 3 * text.len());
        for source in [Some(QueuedText::Literal), Some(QueuedText::Template), None] {
            editor.history_previous();
            assert_eq!(editor.text(), text);
            assert_eq!(editor.queued, source);
        }
        for source in [Some(QueuedText::Template), Some(QueuedText::Literal)] {
            editor.history_next();
            assert_eq!(editor.queued, source);
        }
        editor.history_next();
        assert!(editor.is_empty() && editor.queued.is_none());
    }

    #[test]
    fn shared_prompt_history_skips_other_chats_drafts_in_both_directions() {
        let mut editor = Editor::new();
        let a = SessionId::new();
        let b = SessionId::new();
        let literal = Some(QueuedText::Literal);
        editor.bind_history(a);
        editor.record_history("older");
        editor.remember_unsent(a, "same", literal);
        editor.remember_unsent(b, "same", literal);
        editor.record_history("recent");
        assert_eq!(editor.unsent().count(), 2);
        for text in ["recent", "same", "older"] {
            editor.history_previous();
            assert_eq!(editor.text(), text);
        }
        for text in ["same", "recent"] {
            editor.history_next();
            assert_eq!(editor.text(), text);
        }
        assert_eq!(editor.unsent().collect::<Vec<_>>(), [(b, "same", literal)]);

        // Removing another chat while Up is active preserves our place.
        editor.forget_drafts(b);
        assert_eq!(editor.history_bytes, "oldersamerecent".len());
        assert!(editor.unsent().next().is_none());
        editor.history_previous();
        assert_eq!(editor.text(), "same");
        assert_eq!(editor.queued, literal);
        editor.cancel_recall_or_clear();

        // Even a previously recalled private draft stays with its owner.
        editor.bind_history(b);
        editor.history_previous();
        assert_eq!(editor.text(), "recent");
        editor.history_previous();
        assert_eq!(editor.text(), "older");
        editor.history_next();
        assert_eq!(editor.text(), "recent");
    }

    #[test]
    fn history_has_both_entry_and_byte_bounds() {
        let mut editor = Editor::new();
        for index in 0..200 {
            editor.record_history(&format!("entry {index}"));
        }
        assert_eq!(editor.history.len(), MAX_HISTORY_ENTRIES);
        assert_eq!(editor.history.front().unwrap().text, "entry 100");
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
        assert!(
            editor
                .history
                .iter()
                .map(|entry| entry.text.capacity())
                .sum::<usize>()
                <= MAX_HISTORY_BYTES
        );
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
    fn mapping_fragments_preserves_lines_cursor_and_selection() {
        let mut editor = Editor::new();
        for text in ["", "abcd", "abcd\n\n", "a\t界b\ne\u{301}👩‍💻", "\u{301}\tx"] {
            editor.set_text(text).unwrap();
            let end = editor.text().len();
            for (anchor, cursor) in [(end, end), (0, end), (end, 0)] {
                editor.select(anchor, cursor);
                for (width, height) in [(0, 2), (2, 0), (1, 1), (3, 2), (4, 3), (20, 8)] {
                    for cursor_column in [false, true] {
                        let plain = if cursor_column {
                            editor.display_with_cursor_column(width, height)
                        } else {
                            editor.display(width, height)
                        };
                        let mut mapped = editor.display_with_source(width, height, cursor_column);
                        assert_eq!(plain.source.capacity(), 0);
                        assert_eq!(mapped.source.len(), mapped.lines.len());
                        mapped.source.clear();
                        assert_eq!(plain, mapped);
                    }
                }
            }
        }
    }

    #[test]
    fn selection_columns_restart_after_a_wrapped_tab_and_blank_row() {
        let mut editor = Editor::new();
        editor.set_text("a\t界\n\nxy").unwrap();
        editor.select(1, editor.text().len());
        assert_eq!(
            editor.display(3, 4).selected,
            [(0, 1..3), (1, 0..3), (3, 0..2)]
        );
    }

    #[test]
    fn a_single_cell_tracks_combining_marks_split_tabs_and_replacements() {
        let mut editor = Editor::new();
        editor.set_text("\u{301}\t界").unwrap();
        editor.select(0, editor.text().len());
        let view = editor.display_with_source(1, 6, true);
        assert_eq!(view.lines, ["◌\u{301}", " ", " ", " ", " ", "�"]);
        assert_eq!(view.cursor, (1, 5));
        assert_eq!(view.source[0], [(0, 0..3), (0, 3..5)]);
        for row in &view.source[1..5] {
            assert_eq!(row.as_slice(), &[(2, 0..1)]);
        }
        assert_eq!(view.source[5], [(3, 0..3)]);
        assert_eq!(
            view.selected,
            (0..6).map(|row| (row, 0..1)).collect::<Vec<_>>()
        );
        for (row, byte) in [0, 2, 2, 2, 2, 3].into_iter().enumerate() {
            let hit = editor.click((1, 6, true), row as i32, 0, false);
            assert_eq!(hit.byte, byte, "row {row}");
            assert!(!hit.past_end);
        }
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

    /// Where a click at (`row`, `column`) of a `width` by `height` view lands.
    fn click(editor: &mut Editor, size: (u16, u16), row: i32, column: u16) -> Hit {
        editor.click((size.0, size.1, false), row, column, false)
    }

    #[test]
    fn a_click_moves_the_cursor_to_the_grapheme_drawn_there() {
        let mut editor = Editor::new();
        // Rows of 6: a soft wrap, then a line with a wide character, an emoji family, a
        // combining mark and a tab, and an empty line.
        editor
            .set_text("hello world\na界👨\u{200d}👩\u{200d}👧e\u{301}\tz\n\nend")
            .unwrap();
        let size = (6, 6);
        assert_eq!(
            editor.display(size.0, size.1).lines,
            [
                "hello ",
                "world",
                "a界👨\u{200d}👩\u{200d}👧e\u{301}",
                "    z",
                "",
                "end"
            ]
        );
        let text = editor.text().to_owned();
        let at = |needle: &str| text.find(needle).unwrap();
        // A plain cell, and the first cell of a wrapped row.
        assert_eq!(click(&mut editor, size, 0, 1).byte, 1);
        assert_eq!(click(&mut editor, size, 1, 0).byte, at("world"));
        // Past the end of a row: its end, still on that row.
        let hit = click(&mut editor, size, 1, 5);
        assert_eq!((hit.byte, hit.past_end), (at("\na"), true));
        assert!(!click(&mut editor, size, 1, 4).past_end);
        // Both cells of a wide character and of an emoji cluster take their leading edge.
        assert_eq!(click(&mut editor, size, 2, 1).byte, at("界"));
        assert_eq!(click(&mut editor, size, 2, 2).byte, at("界"));
        assert_eq!(click(&mut editor, size, 2, 4).byte, at("👨"));
        // A combining mark stays with its base.
        assert_eq!(click(&mut editor, size, 2, 5).byte, at("e\u{301}"));
        // A tab's cells, which wrapped to the next row, are before the tab.
        assert_eq!(click(&mut editor, size, 3, 2).byte, at("\tz"));
        assert_eq!(click(&mut editor, size, 3, 4).byte, at("z"));
        // An empty line, and a row below the last one.
        let hit = click(&mut editor, size, 4, 3);
        assert_eq!((hit.byte, hit.past_end), (at("\n\nend") + 1, true));
        let hit = click(&mut editor, size, 5, 1);
        assert_eq!((hit.byte, hit.past_end), (at("end") + 1, false));
        // The cursor is drawn where the click was.
        editor.set_text("ab界c").unwrap();
        click(&mut editor, (8, 2), 0, 3);
        assert_eq!(editor.display(8, 2).cursor, (2, 0));
        // An empty editor puts the cursor at its start, wherever the click is.
        editor.set_text("").unwrap();
        assert_eq!(click(&mut editor, size, 2, 4).byte, 0);
    }

    #[test]
    fn a_click_keeps_a_scrolled_window_still_and_a_drag_past_it_scrolls_by_one_row() {
        let mut editor = Editor::new();
        let lines: Vec<String> = (0..10).map(|n| format!("line {n}")).collect();
        editor.set_text(&lines.join("\n")).unwrap();
        let size = (10, 3);
        // The window ends at the cursor, on the last line.
        assert_eq!(
            editor.display(size.0, size.1).lines,
            ["line 7", "line 8", "line 9"]
        );
        // A click on its top row moves the cursor there, and the rows stay put.
        click(&mut editor, size, 0, 2);
        assert_eq!(&editor.text()[editor.cursor()..][..4], "ne 7");
        let view = editor.display(size.0, size.1);
        assert_eq!(view.lines, ["line 7", "line 8", "line 9"]);
        assert_eq!(view.cursor, (2, 0));
        // The arrow keys keep the window while the cursor stays in it.
        editor.navigate_down(size.0);
        assert_eq!(editor.display(size.0, size.1).lines[0], "line 7");
        // A drag above the window moves one row up and scrolls, selecting from the cursor.
        editor.click((size.0, size.1, false), -1, 0, true);
        let view = editor.display(size.0, size.1);
        assert_eq!(view.lines, ["line 6", "line 7", "line 8"]);
        assert_eq!(view.cursor, (0, 0));
        assert_eq!(editor.selected_text(), Some("line 6\nline 7\nli"));
        // And one below scrolls down, keeping the anchor.
        editor.click((size.0, size.1, false), 3, 9, true);
        assert_eq!(
            editor.display(size.0, size.1).lines,
            ["line 7", "line 8", "line 9"]
        );
        assert_eq!(editor.selected_text(), Some("ne 8\nline 9"));
    }

    #[test]
    fn a_selection_is_replaced_by_typing_and_deleted_by_editing_keys() {
        let mut editor = Editor::new();
        editor.set_text("one two three").unwrap();
        editor.select(4, 7);
        assert_eq!(editor.selected_text(), Some("two"));
        // The selection's cells are drawn, row by row.
        assert_eq!(editor.display(20, 2).selected, [(0, 4..7)]);
        assert_eq!(editor.display(6, 3).selected, [(0, 4..6), (1, 0..1)]);
        editor.type_character('X').unwrap();
        assert_eq!(editor.text(), "one X three");
        editor.undo();
        assert_eq!(editor.text(), "one two three");
        editor.select(8, 3);
        editor.insert("+").unwrap();
        assert_eq!(editor.text(), "one+three");
        editor.select(0, 4);
        editor.backspace();
        assert_eq!(editor.text(), "three");
        editor.select(5, 2);
        editor.delete();
        assert_eq!(editor.text(), "th");
        editor.set_text("alpha beta").unwrap();
        editor.select(0, 5);
        editor.kill_word_right();
        assert_eq!(editor.text(), " beta");
        // Moving the cursor drops the selection; an empty one selects nothing.
        editor.select(1, 3);
        editor.left();
        assert_eq!(editor.selection(), None);
        editor.select(2, 2);
        assert_eq!(editor.selected_text(), None);
        editor.backspace();
        assert_eq!(editor.text(), " eta");
    }

    #[test]
    fn a_wide_character_or_tab_that_wrapped_takes_clicks_on_its_cells() {
        for cursor_column in [false, true] {
            let mut editor = Editor::new();
            // 界 does not fit in the last cell of the first row.
            editor.set_text("abcde界f").unwrap();
            assert_eq!(editor.display(6, 3).lines, ["abcde", "界f"]);
            for column in 0..2 {
                let hit = editor.click((6, 3, cursor_column), 1, column, false);
                assert_eq!((hit.byte, hit.past_end), (5, false));
            }
            assert_eq!(editor.click((6, 3, cursor_column), 1, 2, false).byte, 8);
            // The blank cell it left is past the first row's end, before it.
            let hit = editor.click((6, 3, cursor_column), 0, 5, false);
            assert_eq!((hit.byte, hit.past_end), (5, true));
            // A tab's spaces that spill onto the next row are the tab's.
            editor.set_text("abcd\tz").unwrap();
            assert_eq!(editor.display(6, 3).lines, ["abcd  ", "  z"]);
            for column in 0..2 {
                assert_eq!(
                    editor.click((6, 3, cursor_column), 1, column, false).byte,
                    4
                );
            }
            assert_eq!(editor.click((6, 3, cursor_column), 1, 2, false).byte, 5);
        }
    }

    #[test]
    fn the_cursor_leaving_a_pinned_window_upward_scrolls_it_one_row() {
        let mut editor = Editor::new();
        let lines: Vec<String> = (0..30).map(|n| format!("line {n}")).collect();
        editor.set_text(&lines.join("\n")).unwrap();
        let size = (10, 5);
        assert_eq!(editor.display(size.0, size.1).lines[0], "line 25");
        click(&mut editor, size, 0, 0);
        editor.navigate_up(size.0);
        let view = editor.display(size.0, size.1);
        assert_eq!(
            view.lines,
            ["line 24", "line 25", "line 26", "line 27", "line 28"]
        );
        assert_eq!(view.cursor, (0, 0));
        editor.navigate_up(size.0);
        assert_eq!(editor.display(size.0, size.1).lines[0], "line 23");
        // Down inside the window keeps it.
        editor.navigate_down(size.0);
        assert_eq!(editor.display(size.0, size.1).lines[0], "line 23");
    }

    #[test]
    fn a_yank_replaces_the_selection_and_a_kill_key_kills_it_to_the_ring() {
        let mut editor = Editor::new();
        editor.set_text("alpha beta gamma").unwrap();
        editor.select(6, 10);
        editor.kill_word_left();
        assert_eq!(editor.text(), "alpha  gamma");
        // The killed selection is the last kill, which a yank puts back over another one.
        editor.select(0, 5);
        editor.yank().unwrap();
        assert_eq!(editor.text(), "beta  gamma");
        assert_eq!(editor.selection(), None);
        editor.undo();
        assert_eq!(editor.text(), "alpha  gamma");
    }
}

#[cfg(test)]
mod protected_input {
    use super::*;

    #[test]
    fn public_prefills_and_history_do_not_retain_reserved_fields() {
        let mut editor = Editor::new();
        editor.record_history("previous");
        editor.set_text("draft").unwrap();
        editor.select(1, 4);
        let owner = SessionId::new();
        for text in [
            "secret`fixture`",
            "/secret fixture",
            "s\x1b[0mecret```fixture",
            "before /secret\tfixture",
        ] {
            assert_eq!(editor.insert(text), Err(EditError::Protected));
            assert_eq!(
                editor.complete(1, text, false, false),
                Err(EditError::Protected)
            );
            assert_eq!(editor.set_text(text), Err(EditError::Protected));
            assert_eq!(
                editor.set_draft(text, Some(QueuedText::Literal)),
                Err(EditError::Protected)
            );
            editor.record_history(text);
            editor.record_recovered(text, None);
            editor.record_command(text);
            editor.remember_unsent(owner, text, None);
            assert_eq!(editor.selection(), Some(1..4));
            assert_eq!(editor.text(), "draft");
            assert_eq!(editor.history.len(), 1);
            assert_eq!(editor.history_bytes, "previous".len());
            assert_eq!(editor.edits.undo_bytes, 0);
            assert!(editor.edits.undo.is_empty());
            assert!(editor.unsent().next().is_none());
            assert!(!format!("{editor:?}").contains("fixture"));
        }
        editor.record_history("/secret");
        editor.history_previous();
        assert_eq!(editor.text(), "previous");
        editor.history_next();
        assert_eq!(editor.text(), "draft");
    }

    #[test]
    fn replacement_checks_both_edges_before_mutating_selection_undo_or_kill_ring() {
        let mut e = Editor::new();
        e.set_text("secXet`tail").unwrap();
        e.select(3, 4);
        assert_eq!(e.type_character('r'), Err(EditError::Protected));
        assert_eq!(e.insert("r\x1b[0m"), Err(EditError::Protected));
        assert_eq!(e.complete(3, "r", false, false), Err(EditError::Protected));
        assert_eq!(e.selection(), Some(3..4));
        e.set_text("secXret`tail").unwrap();
        e.select(3, 4);
        e.kill_word_left();
        e.backspace();
        assert_eq!(e.selection(), Some(3..4));
        assert!(e.edits.kills.is_empty());
        assert_eq!(e.edits.kill_bytes, 0);
        e.clear_selection();
        e.backspace();
        e.left();
        e.delete();
        assert_eq!(e.text(), "secXret`tail");
        assert!(e.edits.undo.is_empty());
        e.set_text("r").unwrap();
        e.kill_to_start();
        e.set_text("secXet`tail").unwrap();
        e.select(3, 4);
        assert_eq!(e.yank(), Err(EditError::Protected));
        assert_eq!(e.edits.kill_bytes, 1);
        assert_eq!(e.text(), "secXet`tail");
        assert_eq!(e.selection(), Some(3..4));
    }
}
