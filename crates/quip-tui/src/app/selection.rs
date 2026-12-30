//! Fullscreen mouse selection, after the upstream 1.8.0 `TuiAltScreen`.
//!
//! A left drag selects transcript text cell by cell, a double click selects a word and a triple
//! click a line; a drag after either extends the selection by whole words or lines. Dragging
//! onto the transcript's first or last row scrolls it. Releasing the button copies the
//! selection while `[ui] copy_on_select` is on, as by default, and a flash at the top right of
//! the screen reports the copy; with it off, Ctrl+X copies the selection. Points are document
//! rows and display columns, so a selection stays on its text while the view scrolls or output
//! arrives below it. When a frame moves the selected text to other rows, as rows added above it
//! do, the selection finds it there; when the text is gone, or the width changed, the selection
//! is dropped, so a later copy cannot take text nobody selected.
//!
//! Markdown selections use the source coordinates of the selected graphemes. Other rows
//! rejoin soft wraps and omit decoration. Rows without provenance copy as drawn.

use super::App;
use crate::{
    app::render::{DocumentView, TranscriptView, truncate},
    links,
    network::Action,
    row_source::{RowSource, TableCell},
    terminal::Delivery,
    transcript::safe_text,
};
pub(super) use composer::{ComposerArea, ComposerPointer};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::Line,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The upstream `DOUBLE_CLICK_INTERVAL_MS`: presses on the same word this close together count up.
const CLICK_INTERVAL: Duration = Duration::from_millis(500);
/// A drag held on the transcript's first or last row scrolls it one row this often.
const AUTO_SCROLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long a flash shows: the upstream default, and its `COPY_ERROR_FLASH_DURATION_MS` for a copy that
/// failed.
pub(super) const FLASH_DURATION: Duration = Duration::from_millis(1000);
pub(super) const ERROR_FLASH_DURATION: Duration = Duration::from_millis(5000);
/// Codex's flash for a copy that failed; the clipboard's error goes to `/debug`.
const COPY_FAILED: &str = "Copy failed · try again";
/// The upstream flash for a copy that Ctrl+X makes in fullscreen, of a selection or of the last
/// assistant message.
pub(super) const COPIED: &str = "Copied!";
/// iTerm2's default word characters, which the upstream fullscreen word selection joins words across.
const JOINERS: [&str; 7] = ["/", "-", "+", "\\", "~", "_", "."];

/// A cell of the document: an absolute row and a display column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DocPoint {
    pub row: usize,
    pub col: usize,
    /// Set when `col` is the column after a selected word or line, rather than the cell under
    /// the pointer, which a selection includes.
    pub boundary: bool,
}

impl DocPoint {
    pub fn at(row: usize, col: usize) -> Self {
        Self {
            row,
            col,
            boundary: false,
        }
    }

    fn before(self, other: Self) -> bool {
        (self.row, self.col) < (other.row, other.col)
    }

    fn same_cell(self, other: Self) -> bool {
        (self.row, self.col) == (other.row, other.col)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Unit {
    #[default]
    Char,
    Word,
    Line,
}

/// The last press, which a double or triple click continues.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ClickHistory {
    at: Instant,
    count: u8,
    /// The word under the press, from its first cell to the column after it.
    word: (DocPoint, DocPoint),
}

/// A drag held on the transcript's first or last row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AutoScroll {
    /// -1 scrolls up and 1 down.
    direction: isize,
    /// The pointer's last cell.
    pointer: (u16, u16),
    next: Instant,
}

/// The upstream selection state: an anchor and a head that the pointer moves, with the unit a press
/// chose.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Selection {
    anchor: Option<DocPoint>,
    head: Option<DocPoint>,
    unit: Unit,
    /// The word or line a double or triple click selected; a drag keeps it selected.
    initial: Option<(DocPoint, DocPoint)>,
    /// The left button went down in the transcript and has not come up.
    pressed: bool,
    dragged: bool,
    clicks: Option<ClickHistory>,
    auto_scroll: Option<AutoScroll>,
    /// The selected text as the document showed it, which the next frame finds again.
    held: Option<Held>,
}

/// A selection's text on the document it was made on: the selected cells' text of each
/// selected row, at the width the document was drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Held {
    bounds: (DocPoint, DocPoint),
    width: usize,
    rows: Vec<String>,
    /// Two links can have the same label but different source destinations.
    markdown: Vec<String>,
}

/// Identify the selection without retaining an extra copy of the draft.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DraftSelection {
    session: Option<quip_types::SessionId>,
    branch: Option<quip_types::BranchId>,
    epoch: u64,
}

/// Where an explicit copy came from: the selection a confirmed copy clears,
/// or a command, such as `/model`'s copy, which clears nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CopySource {
    Transcript,
    Composer,
    Release(DraftSelection),
    Cut(DraftSelection),
    Command,
    /// Ctrl+X's copy of a selection, which clears nothing and confirms with the upstream
    /// [`COPIED`], as the key's copy of the last assistant message does.
    MessageKey,
}

/// A selection's copy that the worker has not reported yet.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingCopy {
    chars: usize,
    /// Which selection, if any, the clipboard confirmation belongs to.
    source: Option<CopySource>,
}

/// The state of selection copies, as Codex reports them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Copying {
    pending: Option<PendingCopy>,
    /// Some terminals encode a held Ctrl+X as a stream of ordinary presses.
    /// Don't let the same gesture copy the last reply over the cut text.
    last_cut: Option<Instant>,
    /// A clipboard refusal leaves this selection intact. Do not submit
    /// the bytes the user tried to remove while it is still selected.
    cut_intent: Option<DraftSelection>,
    /// The latest selection released while a copy ran, which the worker copies next. A newer
    /// one replaces it, so the clipboard ends with the last selection.
    next: Option<(String, Option<CopySource>)>,
    /// Why the last copy failed, which `/debug` records.
    pub(super) last_error: Option<String>,
}

impl Copying {
    pub(super) fn in_progress(&self) -> bool {
        self.pending.is_some()
    }
}

/// A transient message at the top right of the fullscreen view, an entry of the upstream
/// `AltScreenFlashContainer`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Flash {
    text: String,
    until: Instant,
}

#[cfg(test)]
impl Flash {
    /// What it says, for other modules' tests.
    pub(super) fn text(&self) -> &str {
        &self.text
    }
}

/// A selection reads the last frame directly, including the history on
/// either side of live tool calls.
enum Rendered<'a, T> {
    View(&'a DocumentView<T>),
    #[cfg(test)]
    Slice(&'a [T]),
}

impl<T> Rendered<'_, T> {
    fn len(&self) -> usize {
        match self {
            Self::View(rows) => rows.len(),
            #[cfg(test)]
            Self::Slice(rows) => rows.len(),
        }
    }

    fn get(&self, row: usize) -> Option<&T> {
        match self {
            Self::View(rows) => rows.get(row),
            #[cfg(test)]
            Self::Slice(rows) => rows.get(row),
        }
    }
}

pub(super) struct Rows<'a> {
    lines: Rendered<'a, Line<'static>>,
    /// A row past the end has no recorded source.
    sources: Rendered<'a, RowSource>,
    width: usize,
}

impl<'a> Rows<'a> {
    /// Keep a frame's rows and source coordinates together, including on redraw.
    pub fn view(view: &'a TranscriptView) -> Self {
        Self {
            lines: Rendered::View(&view.document),
            sources: Rendered::View(&view.sources),
            width: usize::from(view.area.width),
        }
    }

    #[cfg(test)]
    pub fn new(lines: &'a [Line<'static>], width: usize) -> Self {
        Self::sourced(lines, &[], width)
    }

    #[cfg(test)]
    pub fn sourced(lines: &'a [Line<'static>], sources: &'a [RowSource], width: usize) -> Self {
        Self {
            lines: Rendered::Slice(lines),
            sources: Rendered::Slice(sources),
            width,
        }
    }

    fn source(&self, row: usize) -> &RowSource {
        static NO_SOURCE: RowSource = RowSource::from(0);
        self.sources.get(row).unwrap_or(&NO_SOURCE)
    }

    /// Whether `row` continues the line of the row above it after a soft wrap.
    fn continues(&self, row: usize) -> bool {
        row > 0
            && !self.source(row).synthetic
            && !self.source(row - 1).synthetic
            && self.source(row - 1).wraps.is_some()
    }

    /// A row's text as the frame laid it out, cut at the frame's width. Upstream pads text and
    /// Markdown lines to the full width with spaces, so a row with any text is padded the same
    /// way, while an empty row stays empty, as the upstream spacers do.
    pub fn text(&self, row: usize) -> String {
        let mut text = self.content(row);
        if !text.is_empty() {
            let remaining = self.width.saturating_sub(columns(&text));
            text.extend(std::iter::repeat_n(' ', remaining));
        }
        text
    }

    /// A row's text cut at the frame's width, without the padding.
    fn content(&self, row: usize) -> String {
        self.content_at(row, self.width)
    }

    fn content_at(&self, row: usize, width: usize) -> String {
        let Some(line) = self.lines.get(row) else {
            return String::new();
        };
        let mut text = String::new();
        let mut remaining = width;
        'spans: for span in &line.spans {
            for grapheme in span.content.graphemes(true) {
                let width = grapheme.width();
                if width > remaining {
                    break 'spans;
                }
                remaining -= width;
                text.push_str(grapheme);
            }
        }
        text
    }

    /// The rows of the logical line through `row`: back over the rows a soft wrap continues
    /// and forward while the row wraps on.
    fn logical_line(&self, row: usize) -> (usize, usize) {
        let mut first = row;
        while self.continues(first) {
            first -= 1;
        }
        let mut last = row;
        while last + 1 < self.lines.len() && self.continues(last + 1) {
            last += 1;
        }
        (first, last)
    }

    /// The word at `point` and the selectable segments joined to it, looked up in the whole
    /// logical line, so a word that a soft wrap split, such as a long path, is one word. A
    /// point on a row's decoration or past the end of a row that wraps on is looked up in its
    /// row alone. `None` past the end of the text.
    fn word_span(&self, point: DocPoint) -> Option<(DocPoint, DocPoint)> {
        let alone = || {
            word_at(&self.text(point.row), point.col)
                .map(|(start, end)| span(point.row, start, end))
        };
        let (first, last) = self.logical_line(point.row);
        if first == last {
            return alone();
        }
        // The line's text: its first row whole, each later row from its first source column,
        // the spaces each wrap dropped between them, and the last row padded as `text` pads.
        let mut joined = String::new();
        let mut pieces = Vec::with_capacity(last - first + 1);
        // A single inspected line can span thousands of rows. Measure each
        // piece once, including the spaces dropped at the wrap.
        let mut at = 0;
        for row in first..=last {
            let content = if row == last {
                self.text(row)
            } else {
                self.content(row)
            };
            let from = if row == first {
                0
            } else {
                usize::from(self.source(row).start)
            };
            let piece = super::search::slice_columns(&content, from, usize::MAX - from);
            let end = at + columns(piece);
            pieces.push(LinePiece { at, end, row, from });
            joined.push_str(piece);
            at = end;
            if row < last {
                let gap = usize::from(self.source(row).wraps.unwrap_or(0));
                joined.extend(std::iter::repeat_n(' ', gap));
                at += gap;
            }
        }
        let Some(clicked) = pieces.iter().find(|piece| {
            piece.row == point.row
                && point.col >= piece.from
                && point.col - piece.from < piece.end - piece.at
        }) else {
            return alone();
        };
        let column = clicked.at + point.col - clicked.from;
        let (start, end) = word_segments(&joined, |segment| {
            (segment.start..segment.end).contains(&column)
        })
        .map(|(first, last)| (first.start, last.end))?;
        // A start in a gap starts the next row; an end in one ends the row before it.
        let start = pieces
            .iter()
            .find(|piece| start < piece.end)
            .map(|piece| DocPoint::at(piece.row, piece.from + start.saturating_sub(piece.at)))?;
        let end = pieces
            .iter()
            .rev()
            .find(|piece| end > piece.at)
            .map(|piece| DocPoint {
                row: piece.row,
                col: piece.from + end.min(piece.end) - piece.at,
                boundary: true,
            })?;
        Some((start, end))
    }

    /// The whole logical line through `row`, from its first row's start to its last row's end.
    fn line_span(&self, row: usize) -> (DocPoint, DocPoint) {
        let (first, last) = self.logical_line(row);
        let end = columns(&self.text(last));
        (
            DocPoint::at(first, 0),
            DocPoint {
                row: last,
                col: end,
                boundary: true,
            },
        )
    }

    /// A row as the screen shows it, which the highlight reads. With the scrollbar, that is the upstream
    /// screen line after `paintScrollbar`: the row cut before the last column and padded up to
    /// it, then the scrollbar's cell, so every row reaches the scrollbar, a blank one included.
    fn screen_text(&self, row: usize, scrollbar: bool) -> String {
        if !scrollbar || self.width == 0 {
            return self.text(row);
        }
        let mut text = self.content_at(row, self.width - 1);
        let padding = self.width - 1 - columns(&text);
        text.extend(std::iter::repeat_n(' ', padding));
        text.push('│');
        text
    }
}

/// One row's part of a logical line that [`Rows::word_span`] joins: the line's columns it
/// takes, and its row and the row's column there.
struct LinePiece {
    at: usize,
    end: usize,
    row: usize,
    from: usize,
}

impl Selection {
    /// The upstream left press: count the click, then anchor a cell, or select the word or the line
    /// under it for a second or third click on the same word.
    pub fn press(&mut self, point: DocPoint, rows: &Rows<'_>, now: Instant) {
        self.auto_scroll = None;
        self.pressed = true;
        let word = rows.word_span(point);
        let count = self.count_click(word, now);
        let range = match count {
            2 => word,
            3 => Some(rows.line_span(point.row)),
            _ => None,
        };
        self.unit = match (range, count) {
            (Some(_), 2) => Unit::Word,
            (Some(_), _) => Unit::Line,
            (None, _) => Unit::Char,
        };
        self.initial = range;
        self.anchor = Some(range.map_or(point, |range| range.0));
        self.head = Some(range.map_or(point, |range| range.1));
        self.dragged = false;
    }

    /// Whether the last press selects by character: neither a double click's word nor a triple
    /// click's line.
    pub fn by_char(&self) -> bool {
        self.unit == Unit::Char
    }

    /// The upstream `getClickCount`: presses on the same word within the interval count one to
    /// three, then start over. A press with no word under it counts one and is forgotten.
    fn count_click(&mut self, word: Option<(DocPoint, DocPoint)>, now: Instant) -> u8 {
        let count = match (word, self.clicks) {
            (Some(word), Some(previous))
                if now.saturating_duration_since(previous.at) <= CLICK_INTERVAL
                    && previous.word == word =>
            {
                previous.count % 3 + 1
            }
            _ => 1,
        };
        self.clicks = word.map(|word| ClickHistory {
            at: now,
            count,
            word,
        });
        count
    }

    /// A Shift+left press at `point` with a selection: extend it from its anchor, in its unit,
    /// and keep dragging while the button is held. Returns false without a selection.
    pub fn shift_press(&mut self, point: DocPoint, rows: &Rows<'_>) -> bool {
        if self.bounds().is_none() {
            return false;
        }
        self.auto_scroll = None;
        self.pressed = true;
        self.dragged = true;
        self.clicks = None;
        self.extend(point, rows);
        true
    }

    /// A left drag to `point`. Returns false when no press in the transcript started one.
    pub fn drag(&mut self, point: DocPoint, rows: &Rows<'_>) -> bool {
        if !self.pressed || self.anchor.is_none() {
            return false;
        }
        self.dragged = true;
        self.clicks = None;
        self.extend(point, rows);
        true
    }

    /// The left button came up at `point`. Returns `None` when no press in the transcript
    /// started a selection, and otherwise whether this was a plain click: a single press
    /// released on its own cell without a drag.
    pub fn release(&mut self, point: DocPoint, rows: &Rows<'_>) -> Option<bool> {
        if !self.pressed {
            return None;
        }
        self.pressed = false;
        self.auto_scroll = None;
        let anchor = self.anchor?;
        self.extend(point, rows);
        Some(!self.dragged && self.unit == Unit::Char && anchor.same_cell(point))
    }

    /// The upstream `updateSelectionFocus`: move the head to `point`, or for a word or line selection,
    /// to the end of the word or line there that lies away from the one first selected.
    pub fn extend(&mut self, point: DocPoint, rows: &Rows<'_>) {
        let Some(initial) = self.initial.filter(|_| self.unit != Unit::Char) else {
            self.head = Some(point);
            return;
        };
        let range = match self.unit {
            Unit::Word => rows.word_span(point),
            _ => Some(rows.line_span(point.row)),
        };
        let Some(range) = range else {
            return;
        };
        if range.0.before(initial.0) {
            self.anchor = Some(initial.1);
            self.head = Some(range.0);
        } else {
            self.anchor = Some(initial.0);
            self.head = Some(range.1);
        }
    }

    /// The selected span from its first point to its last, or `None` when nothing is selected.
    pub fn bounds(&self) -> Option<(DocPoint, DocPoint)> {
        let (anchor, head) = (self.anchor?, self.head?);
        if anchor.same_cell(head) {
            None
        } else if anchor.before(head) {
            Some((anchor, head))
        } else {
            Some((head, anchor))
        }
    }

    /// A copy joins source from adjacent messages and tool results with one newline.
    pub fn text(&self, rows: &Rows<'_>) -> Option<String> {
        Self::text_between(rows, self.bounds()?)
    }

    /// Use the same source columns as a copy, stopping at the first row
    /// with text. A drag can cover only controls, borders and blank rows.
    fn has_text(&self, rows: &Rows<'_>) -> bool {
        let Some((first, last)) = self.bounds() else {
            return false;
        };
        (first.row..=last.row).any(|row| {
            if rows.source(row).synthetic {
                return false;
            }
            let left = if row == first.row {
                first
            } else {
                DocPoint::at(row, 0)
            };
            let right = if row == last.row {
                last
            } else {
                DocPoint::at(row, rows.width)
            };
            Self::text_between(rows, (left, right)).is_some()
        })
    }

    fn text_between(rows: &Rows<'_>, bounds: (DocPoint, DocPoint)) -> Option<String> {
        let parts = Self::selected_parts(rows, bounds, false);
        (!parts.is_empty()).then(|| parts.join("\n"))
    }

    fn selected_parts(
        rows: &Rows<'_>,
        bounds: (DocPoint, DocPoint),
        markdown_only: bool,
    ) -> Vec<String> {
        let mut parts = Vec::new();
        let mut start = bounds.0.row;
        while start <= bounds.1.row {
            let doc = rows.source(start).markdown.as_ref();
            let mut end = start;
            while end < bounds.1.row
                && match (doc, &rows.source(end + 1).markdown) {
                    (None, None) => true,
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    _ => false,
                }
            {
                end += 1;
            }
            let range = (
                if start == bounds.0.row {
                    bounds.0
                } else {
                    DocPoint::at(start, 0)
                },
                if end == bounds.1.row {
                    bounds.1
                } else {
                    DocPoint::at(end, rows.width)
                },
            );
            if let Some(doc) = doc {
                let mut selected = Vec::new();
                for row in start..=end {
                    let Some(pieces) = &rows.source(row).pieces else {
                        continue;
                    };
                    let content = rows.content(row);
                    let (from, to) = selected_columns(&content, row, range, 0, usize::MAX);
                    for piece in pieces.iter() {
                        if let Some(source) = piece.selection(&content, from..to) {
                            selected.push(source);
                        }
                    }
                }
                parts.extend(
                    doc.selected(selected)
                        .or_else(|| Self::drawn_text(rows, range)),
                );
            } else if !markdown_only {
                parts.extend(Self::drawn_text(rows, range));
            }
            start = end + 1;
        }
        parts
    }

    fn drawn_text(rows: &Rows<'_>, bounds: (DocPoint, DocPoint)) -> Option<String> {
        let mut lines: Vec<CopiedLine> = Vec::new();
        // The open table row, whose cells later rows continue.
        let mut table: Option<TableLine> = None;
        // The spaces a soft wrap dropped after the previous row, which this row continues.
        let mut joins: Option<u16> = None;
        for row in bounds.0.row..=bounds.1.row {
            let source = rows.source(row);
            if source.synthetic {
                lines.extend(table.take().map(TableLine::finish));
                joins = None;
                continue;
            }
            let content = rows.content(row);
            let (from, to) = selected_columns(&content, row, bounds, 0, usize::MAX);
            if let Some(cells) = &source.cells {
                if joins.is_none() || table.is_none() {
                    lines.extend(table.take().map(TableLine::finish));
                }
                table
                    .get_or_insert_with(|| TableLine::new(cells.len(), source.quote))
                    .add(&content, (from, to), cells);
                joins = source.wraps;
                if joins.is_none() {
                    lines.extend(table.take().map(TableLine::finish));
                }
                continue;
            }
            lines.extend(table.take().map(TableLine::finish));
            let start = usize::from(source.start);
            let (hole_start, hole_end) = (usize::from(source.hole.0), usize::from(source.hole.1));
            let mut piece = String::new();
            let mut take = |from: usize, to: usize| {
                if from < to {
                    piece.push_str(super::search::slice_columns(&content, from, to - from));
                }
            };
            let first = from.max(start);
            if hole_start < hole_end {
                take(first, to.min(hole_start));
                take(first.max(hole_end), to);
            } else {
                take(first, to);
            }
            match (joins, lines.last_mut()) {
                (Some(gap), Some(line)) => {
                    // A row that a drag started right of adds no gap before the next.
                    if !line.text.is_empty() {
                        line.text.extend(std::iter::repeat_n(' ', usize::from(gap)));
                    }
                    line.text.push_str(&piece);
                }
                _ => {
                    // The selection holds the line's start, and the spaces its wrap left off
                    // the screen.
                    let whole = !rows.continues(row) && from <= start;
                    let mut text = String::new();
                    if whole {
                        text.extend(std::iter::repeat_n(' ', usize::from(source.lead)));
                    }
                    text.push_str(&piece);
                    lines.push(CopiedLine {
                        text,
                        quote: source.quote,
                        nest: source.nest,
                        whole,
                    });
                }
            }
            joins = source.wraps;
        }
        lines.extend(table.take().map(TableLine::finish));
        // Newlines, tabs and Markdown prefixes alone do not make a copy.
        if !lines.iter().any(|line| !js_trim_end(&line.text).is_empty()) {
            return None;
        }
        let several = lines.len() > 1;
        let quoted = lines.iter().map(|line| line.quote).min().unwrap_or(0);
        let nested = lines.iter().filter_map(|line| line.nest).min();
        let mut text = String::new();
        for (index, line) in lines.iter().enumerate() {
            if index > 0 {
                text.push('\n');
            }
            let mut copied = String::new();
            if several && line.whole {
                for _ in quoted..line.quote {
                    copied.push_str("> ");
                }
                if let (Some(nest), Some(nested)) = (line.nest, nested) {
                    copied.extend(std::iter::repeat_n(' ', usize::from(nest - nested)));
                }
            }
            copied.push_str(&line.text);
            text.push_str(js_trim_end(&copied));
        }
        let text: String = text
            .chars()
            .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
            .collect();
        (!text.is_empty()).then_some(text)
    }

    /// Before a frame replaces the document: remember the selected text of `rows`, the
    /// document the selection was made on, unless that is remembered already.
    pub fn hold(&mut self, rows: &Rows<'_>) {
        let Some(bounds) = self.bounds() else {
            self.held = None;
            return;
        };
        if self
            .held
            .as_ref()
            .is_some_and(|held| held.bounds == bounds && held.width == rows.width)
        {
            return;
        }
        self.held = Some(Held {
            bounds,
            width: rows.width,
            rows: selected_rows(rows, bounds),
            markdown: Self::selected_parts(rows, bounds, true),
        });
    }

    /// After a frame replaced the document with `rows`: find the remembered text where it
    /// was, or the fewest rows away, and move the selection there. A row whose text changed
    /// in place, such as a spinner's, is tolerated while the first and last selected rows
    /// still match. A selection whose text the frame no longer shows, or shows at another
    /// width, is dropped. A drag in progress can keep its place only if the
    /// selected Markdown still matches, including any hidden link destinations.
    pub fn follow(&mut self, rows: &Rows<'_>) {
        let Some(held) = self
            .held
            .as_ref()
            .filter(|held| self.bounds() == Some(held.bounds))
        else {
            return;
        };
        match held.find(rows) {
            Some((0, true)) => {}
            Some((shift, _)) => {
                self.shift(shift);
                self.held = None;
                self.hold(rows);
            }
            None if self.pressed
                && Self::selected_parts(rows, held.bounds, true) == held.markdown =>
            {
                self.held = None;
                self.hold(rows);
            }
            None => self.clear(),
        }
    }

    /// Move every point of the selection `by` rows.
    fn shift(&mut self, by: isize) {
        let moved = |point: DocPoint| DocPoint {
            row: point.row.saturating_add_signed(by),
            ..point
        };
        self.anchor = self.anchor.map(moved);
        self.head = self.head.map(moved);
        self.initial = self.initial.map(|(start, end)| (moved(start), moved(end)));
        self.clicks = None;
    }

    /// The upstream `clearTextSelection`: drop the selection and any press or drag, but keep the click
    /// history.
    pub fn clear(&mut self) {
        *self = Self {
            clicks: self.clicks,
            ..Self::default()
        };
    }

    /// The upstream `resetTextSelection`: also forget the last click.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Codex's focus-out handling: a drag in progress ends without copying, and what it
    /// selected stays, as a selection already released does. A press that selected nothing
    /// is dropped.
    pub fn focus_lost(&mut self) {
        let pressed = self.pressed;
        self.pressed = false;
        self.dragged = false;
        self.auto_scroll = None;
        self.clicks = None;
        if pressed && self.bounds().is_none() {
            self.anchor = None;
            self.head = None;
            self.unit = Unit::Char;
            self.initial = None;
        }
    }

    /// The upstream `updateSelectionAutoScroll`: a drag on the first transcript row scrolls up and one
    /// on the last row scrolls down, one row per interval while it stays there.
    fn hold_edge(&mut self, direction: isize, pointer: (u16, u16), now: Instant) {
        if direction == 0 {
            self.auto_scroll = None;
        } else if let Some(auto) = &mut self.auto_scroll {
            auto.direction = direction;
            auto.pointer = pointer;
        } else {
            self.auto_scroll = Some(AutoScroll {
                direction,
                pointer,
                next: now + AUTO_SCROLL_INTERVAL,
            });
        }
    }
}

impl Held {
    /// How many rows `rows` moved the held text, and whether every selected row still
    /// matches: 0 where it was, or the fewest rows away, first where every row matches and
    /// then where the first and last do, as when a spinner inside it moved on. `None` when
    /// the text is gone or the width changed.
    fn find(&self, rows: &Rows<'_>) -> Option<(isize, bool)> {
        if self.width != rows.width {
            return None;
        }
        let (start, end) = self.bounds;
        let last = self.rows.len() - 1;
        let matches = |shift: isize, all: bool| {
            let (Some(first), Some(final_row)) = (
                start.row.checked_add_signed(shift),
                end.row.checked_add_signed(shift),
            ) else {
                return false;
            };
            if final_row >= rows.lines.len() {
                return false;
            }
            let moved = (
                DocPoint {
                    row: first,
                    ..start
                },
                DocPoint {
                    row: final_row,
                    ..end
                },
            );
            let same = |index: usize| selected_row(rows, first + index, moved) == self.rows[index];
            same(0)
                && same(last)
                && (!all || (1..last).all(same))
                && Selection::selected_parts(rows, moved, true) == self.markdown
        };
        if matches(0, true) {
            return Some((0, true));
        }
        if matches(0, false) {
            return Some((0, false));
        }
        let limit = rows.lines.len() as isize;
        [true, false].into_iter().find_map(|all| {
            (1..=limit)
                .flat_map(|distance| [-distance, distance])
                .find(|&shift| matches(shift, all))
                .map(|shift| (shift, all))
        })
    }
}

impl crate::markdown::copy::Piece {
    fn selection(
        &self,
        line: &str,
        selected: std::ops::Range<usize>,
    ) -> Option<std::ops::Range<usize>> {
        let first = usize::from(self.columns.start);
        let last = usize::from(self.columns.end);
        let from = first.max(selected.start);
        let to = last.min(selected.end);
        if from >= to {
            return None;
        }
        if from == first && to == last {
            return Some(self.source.clone());
        }
        let text = super::search::slice_columns(line, first, last - first);
        if text.len() != self.source.len() {
            return None;
        }
        let prefix = super::search::slice_columns(text, 0, from - first);
        let piece = super::search::slice_columns(text, from - first, to - from);
        let start = self.source.start + prefix.len();
        Some(start..start + piece.len())
    }
}

/// One logical line of a copy before its prefixes.
struct CopiedLine {
    text: String,
    quote: u8,
    nest: Option<u16>,
    /// The selection holds the line's first column.
    whole: bool,
}

/// A table row being copied: each cell's text over the rows of the table row.
struct TableLine {
    cells: Vec<String>,
    /// The selection reached the cell.
    touched: Vec<bool>,
    /// The spaces the cell's wrap dropped after the previous row.
    gaps: Vec<Option<u16>>,
    quote: u8,
}

impl TableLine {
    fn new(cells: usize, quote: u8) -> Self {
        Self {
            cells: vec![String::new(); cells],
            touched: vec![false; cells],
            gaps: vec![None; cells],
            quote,
        }
    }

    /// Add the selected columns `(from, to)` of a row drawn as `content`.
    fn add(&mut self, content: &str, (from, to): (usize, usize), cells: &[TableCell]) {
        for (index, cell) in cells.iter().enumerate().take(self.cells.len()) {
            let (start, end) = (
                from.max(usize::from(cell.columns.0)),
                to.min(usize::from(cell.columns.1)),
            );
            if start < end {
                self.touched[index] = true;
                let piece = super::search::slice_columns(content, start, end - start).trim();
                if !piece.is_empty() {
                    let text = &mut self.cells[index];
                    if !text.is_empty() {
                        let gap = self.gaps[index].unwrap_or(1);
                        text.extend(std::iter::repeat_n(' ', usize::from(gap)));
                    }
                    text.push_str(piece);
                }
            }
            self.gaps[index] = cell.wraps;
        }
    }

    /// The table row as a line: the cells the selection reached, a tab apart.
    fn finish(self) -> CopiedLine {
        let cells: Vec<String> = self
            .cells
            .into_iter()
            .zip(self.touched)
            .filter_map(|(text, touched)| touched.then_some(text))
            .collect();
        CopiedLine {
            text: cells.join("\t"),
            quote: self.quote,
            nest: None,
            whole: false,
        }
    }
}

/// The text of the selected cells of each row `bounds` covers.
fn selected_rows(rows: &Rows<'_>, bounds: (DocPoint, DocPoint)) -> Vec<String> {
    (bounds.0.row..=bounds.1.row)
        .map(|row| selected_row(rows, row, bounds))
        .collect()
}

/// The text of the cells of `row` that `bounds` covers.
fn selected_row(rows: &Rows<'_>, row: usize, bounds: (DocPoint, DocPoint)) -> String {
    let content = rows.content(row);
    let (from, to) = selected_columns(&content, row, bounds, 0, usize::MAX);
    if from < to {
        super::search::slice_columns(&content, from, to - from).to_owned()
    } else {
        String::new()
    }
}

fn span(row: usize, start: usize, end: usize) -> (DocPoint, DocPoint) {
    (
        DocPoint::at(row, start),
        DocPoint {
            row,
            col: end,
            boundary: true,
        },
    )
}

/// The display columns `text` covers, grapheme by grapheme as the terminal draws it.
fn columns(text: &str) -> usize {
    text.graphemes(true).map(UnicodeWidthStr::width).sum()
}

/// The upstream `getGraphemeCellRange`: the cells of the grapheme drawn at `column`.
fn grapheme_cells(text: &str, column: usize) -> Option<(usize, usize)> {
    let mut start = 0;
    for grapheme in text.graphemes(true) {
        let width = grapheme.width();
        if width > 0 && (start..start + width).contains(&column) {
            return Some((start, start + width));
        }
        start += width;
    }
    None
}

/// The upstream `getWordSelection`: the word segment at `column` and the selectable segments joined to
/// it, or the other segment there, such as a run of spaces. `None` past the end of the text.
/// A segment is selectable when it holds a letter or digit or is a joiner, and two selectable
/// neighbors join when either is a joiner.
fn word_at(text: &str, column: usize) -> Option<(usize, usize)> {
    word_segments(text, |segment| {
        (segment.start..segment.end).contains(&column)
    })
    .map(|(first, last)| (first.start, last.end))
}

/// [`word_at`] by byte offsets: the word at the grapheme starting at byte `byte` of `text`.
pub(super) fn word_bytes(text: &str, byte: usize) -> Option<std::ops::Range<usize>> {
    word_segments(text, |segment| segment.bytes.contains(&byte))
        .map(|(first, last)| first.bytes.start..last.bytes.end)
}

#[derive(Clone)]
struct Segment {
    start: usize,
    end: usize,
    bytes: std::ops::Range<usize>,
    selectable: bool,
    joiner: bool,
}

/// The first and last segments of the word whose segment `clicked` picks.
fn word_segments(text: &str, clicked: impl Fn(&Segment) -> bool) -> Option<(Segment, Segment)> {
    let mut start = 0;
    let mut segments = text.split_word_bound_indices().map(|(byte, segment)| {
        let end = start + columns(segment);
        let joiner = JOINERS.contains(&segment);
        let part = Segment {
            start,
            end,
            bytes: byte..byte + segment.len(),
            selectable: joiner || segment.chars().any(char::is_alphanumeric),
            joiner,
        };
        start = end;
        part
    });
    // Keep only the current word. A long line of punctuation can have a
    // segment per byte, most of them beyond the clicked word.
    let mut last = segments.next()?;
    let mut first = last.clone();
    let mut hit = clicked(&last);
    for next in segments {
        let joins = last.selectable && next.selectable && (last.joiner || next.joiner);
        if !joins {
            if hit {
                return Some((first, last));
            }
            first = next.clone();
        }
        hit = hit || clicked(&next);
        last = next;
    }
    hit.then_some((first, last))
}

/// The upstream `getSelectionColumns`: the cells of `line`, document row `row`, that `bounds` covers
/// between `min` and `max`. The first row starts at the whole grapheme under its point, and
/// the last row ends after the grapheme under its point, or at its boundary.
fn selected_columns(
    line: &str,
    row: usize,
    (start, end): (DocPoint, DocPoint),
    min: usize,
    max: usize,
) -> (usize, usize) {
    let width = columns(line);
    let mut from = min;
    let mut to = width.min(max);
    if row == start.row {
        from = grapheme_cells(line, start.col).map_or(start.col.min(width), |cells| cells.0);
    }
    if row == end.row {
        to = if end.boundary {
            end.col.min(width)
        } else {
            grapheme_cells(line, end.col).map_or((end.col + 1).min(width), |cells| cells.1)
        };
    }
    (from.max(min), to.min(max))
}

/// JavaScript's `trimEnd`, which `String.prototype` whitespace defines: Unicode spaces and line
/// breaks and U+FEFF, but not U+0085.
fn js_trim_end(text: &str) -> &str {
    text.trim_end_matches(|ch: char| (ch.is_whitespace() && ch != '\u{0085}') || ch == '\u{feff}')
}

impl App {
    /// The last frame's document, which selections read.
    pub(super) fn selection_rows(&self) -> Rows<'_> {
        Rows::view(&self.view)
    }

    /// The upstream `getScrollSelectionPoint`: the document cell under a screen cell, with the row held
    /// to the transcript rows on screen and the column to the transcript's width.
    fn document_point(&self, column: u16, row: u16) -> Option<DocPoint> {
        let area = self.view.area;
        if area.is_empty() {
            return None;
        }
        let y = row.clamp(area.y, area.bottom() - 1) - area.y;
        let last = self.view.document.len().saturating_sub(1);
        let col = column.saturating_sub(area.x).min(area.width - 1);
        Some(DocPoint::at(
            (self.scroll.top() + usize::from(y)).min(last),
            usize::from(col),
        ))
    }

    /// Use the same last-frame hit regions as a plain left click. A modal
    /// may cover a link or replace the document without clearing its rows.
    pub(super) fn hand_pointer(&self) -> bool {
        let Some((column, row)) = self.hover_cell else {
            return false;
        };
        if self.terminal_unfocused
            || self.gent.busy()
            || self.switching
            || self.screen != super::Screen::Chat
        {
            return false;
        }
        if self.viewing_image() {
            return self.image_close_at(column, row);
        }
        if !self.fullscreen || self.images.dismissed {
            return false;
        }
        if self.flash_at(column, row) {
            return false;
        }
        if let Some(search) = &self.search
            && search.covers(column, row)
        {
            return search.button_at(column, row);
        }
        if self.allocation_tab_at(column, row) {
            return true;
        }
        if let Some(settings) = &self.settings {
            return settings.clickable_at(column, row);
        }
        if self.dialog_open() {
            return false;
        }
        if self.agent_hit_at(column, row)
            || self
                .view
                .jump_button
                .as_ref()
                .is_some_and(|(y, columns)| *y == row && columns.contains(&column))
        {
            return true;
        }
        if self.image_at(column, row).is_some() {
            return self.image_frame_ready()
                && self.can_open_delayed_dialog()
                && !self.reduction_open();
        }
        let Some(index) = self.clickable_row(column, row) else {
            return false;
        };
        self.document_point(column, row)
            .is_some_and(|point| self.link_at(column, point).is_some())
            || self.stream_button_at(column, row)
            || self.listing_button(index)
            || self.job_button(index, column).is_some()
            || (self.view.transcript.contains(&index)
                && self
                    .transcript
                    .region_at(index - self.view.transcript.start, column, self.view.width)
                    .is_some())
    }

    /// Selection's part of `mouse()`, after the settings modal and the jump button. Returns
    /// `None` for events it leaves to the wheel arms, and otherwise whether to redraw.
    pub(super) fn select_mouse(
        &mut self,
        mouse: crossterm::event::MouseEvent,
        actions: &mpsc::Sender<Action>,
    ) -> Option<bool> {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};
        if !self.fullscreen {
            return None;
        }
        let now = Instant::now();
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                // A press outside the editor ends its drag, and one in the transcript drops its
                // selection.
                self.composer_pointer.release();
                if !self
                    .view
                    .area
                    .contains(Position::new(mouse.column, mouse.row))
                {
                    // Only transcript rows are selectable; a press in the dock drops the
                    // selection.
                    let visible = self.selection.bounds().is_some();
                    self.selection.reset();
                    return Some(visible);
                }
                self.editor.clear_selection();
                let point = self.document_point(mouse.column, mouse.row)?;
                let rows = Rows::view(&self.view);
                self.pressed_link = None;
                self.pressed_job = None;
                // Shift+click extends a selection from its anchor, as Codex's does.
                if mouse.modifiers.contains(KeyModifiers::SHIFT)
                    && self.selection.shift_press(point, &rows)
                {
                    return Some(true);
                }
                self.selection.press(point, &rows, now);
                // As upstream, the link a click opens is the one under its press, and only a
                // press that selects no word or line can be such a click.
                if self.selection.by_char() {
                    self.pressed_link = self.link_at(mouse.column, point);
                    self.pressed_job = self.job_button(point.row, mouse.column);
                    self.press_image(mouse);
                }
                Some(true)
            }
            MouseEventKind::Down(MouseButton::Right)
                if self
                    .view
                    .area
                    .contains(Position::new(mouse.column, mouse.row)) =>
            {
                // A right click copies the selection, as Codex's does; without one it does
                // nothing.
                let rows = self.selection_rows();
                let text = self.selection.text(&rows)?;
                self.copy_text(text, Some(CopySource::Transcript), actions);
                Some(true)
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let point = self.document_point(mouse.column, mouse.row)?;
                let area = self.view.area;
                let rows = Rows::view(&self.view);
                if !self.selection.drag(point, &rows) {
                    return Some(false);
                }
                let direction = if mouse.row <= area.y {
                    -1
                } else if mouse.row >= area.bottom() - 1 {
                    1
                } else {
                    0
                };
                self.selection
                    .hold_edge(direction, (mouse.column, mouse.row), now);
                Some(true)
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let point = self.document_point(mouse.column, mouse.row)?;
                let rows = Rows::view(&self.view);
                let released = self.selection.release(point, &rows);
                let link = self.pressed_link.take();
                let job = self.pressed_job.take();
                // The upstream order for a click, a left press and release on one cell with no drag
                // between them: the OSC 8 link under it opens, then the item it hit toggles, and a
                // click nothing takes drops the selection. A click's selection is a single cell,
                // which shows nothing, so it is dropped either way.
                if released? {
                    if let Some(target) = link {
                        self.open_link(&target, actions);
                    } else if job == self.job_button(point.row, mouse.column)
                        && !self.click_image(mouse)
                        && !self.click_stream(mouse.column, mouse.row, actions)
                    {
                        self.click(mouse.column, mouse.row);
                    }
                    self.selection.clear();
                } else if self.preferences.ui.copy_on_select
                    && let Some(text) = self.selection.text(&rows)
                {
                    // Copy on release, as Codex and upstream do by default. The worker copies, so
                    // a slow clipboard tool never holds the screen.
                    self.copy_text(text, None, actions);
                }
                Some(true)
            }
            _ => None,
        }
    }

    /// The target of the link drawn at screen `column` of `point`'s row, which the scrollbar's
    /// column never holds.
    fn link_at(&self, column: u16, point: DocPoint) -> Option<Arc<str>> {
        let area = self.view.area;
        let text = area.width.saturating_sub(u16::from(self.view.scrollbar));
        if column < area.x || column - area.x >= text {
            return None;
        }
        let links = self.view.sources.get(point.row)?.links.as_deref()?;
        links::at(links, point.col).map(|link| link.target.clone())
    }

    /// Ask the worker to open `target` with the system's opener. A full queue, or a failure the
    /// worker reports, flashes why.
    fn open_link(&mut self, target: &str, actions: &mpsc::Sender<Action>) {
        if actions
            .try_send(Action::OpenLink(target.to_owned()))
            .is_err()
        {
            self.link_failed("the worker's queue is full".into());
        }
    }

    /// Flash why a link did not open, for as long as a failed copy's flash.
    pub(super) fn link_failed(&mut self, error: String) {
        self.screen_flash(&format!("Open failed · {error}"), ERROR_FLASH_DURATION);
    }

    /// A live pointer selection in either pane. A retained highlight after
    /// release, a plain click and a drag over padding have no copy hint.
    fn selecting_text(&self) -> bool {
        if self.composer_pointer.pressed {
            return self.editor.selection().is_some();
        }
        self.selection.pressed && self.selection.has_text(&self.selection_rows())
    }

    pub(super) fn selection_hint(&self, width: usize) -> Option<String> {
        if !self.fullscreen || !self.selecting_text() {
            return None;
        }
        let hint = if self.preferences.ui.copy_on_select {
            if width >= "Release to copy to clipboard".len() {
                "Release to copy to clipboard"
            } else {
                "Release to copy"
            }
            .to_owned()
        } else {
            let key = self.keymap.display(if self.composer_pointer.pressed {
                crate::keymap::Action::TuiInputCopy
            } else {
                crate::keymap::Action::AppMessageCopy
            });
            if key.is_empty() || !self.view.editor_keys || self.search.is_some() {
                return None;
            }
            format!("{key} to copy selection")
        };
        // Use the same order as selection_key if the user's Copy
        // binding conflicts with the contextual Cut shortcut.
        if self.composer_pointer.pressed && self.draft_can_cut() {
            use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
            let key = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
            if self.keymap.cuts_draft(&key) {
                const CUT: &str = "Ctrl+X to cut";
                if !self.preferences.ui.copy_on_select
                    && self
                        .keymap
                        .matches(crate::keymap::Action::TuiInputCopy, &key)
                {
                    return Some(truncate(CUT, width, "…"));
                }
                if hint.width() + " · ".width() + CUT.width() <= width {
                    return Some(format!("{hint} · {CUT}"));
                }
            }
        }
        Some(truncate(&hint, width, "…"))
    }

    /// The upstream focus-out: a drag in progress ends, and a transcript search label loses its hover
    /// underline. Returns whether the screen must redraw.
    pub(super) fn focus_lost(&mut self) -> bool {
        let selection = self.selecting_text();
        self.composer_pointer.release();
        self.selection.focus_lost();
        let hover = self
            .search
            .as_mut()
            .is_some_and(super::search::Search::clear_hover);
        selection || hover
    }

    /// The upstream fullscreen `flash`: show `text` at the top right for `lasts`, below any flash
    /// already showing.
    pub(super) fn screen_flash(&mut self, text: &str, lasts: Duration) {
        self.flashes.push(Flash {
            text: safe_text(text),
            until: Instant::now() + lasts,
        });
    }

    fn draft_selection(&self) -> Option<DraftSelection> {
        Some(DraftSelection {
            session: self.session.as_ref().map(|s| s.id),
            branch: self.branch.as_ref().map(|b| b.id),
            epoch: self.editor.selection_epoch()?,
        })
    }

    fn clipboard_feedback(&mut self, text: &str, lasts: Duration) {
        self.screen_flash(text, lasts);
        if !self.fullscreen {
            self.status = text.to_owned();
        }
    }

    fn clipboard_failure(&mut self, source: Option<CopySource>, error: String) {
        self.copying.last_error = Some(error);
        let message = if matches!(source, Some(CopySource::Cut(_))) {
            "Cut failed · draft kept"
        } else {
            COPY_FAILED
        };
        self.clipboard_feedback(message, ERROR_FLASH_DURATION);
    }

    /// One clipboard write runs at a time. A newer release or cut replaces
    /// any waiting one so a triple click's line follows its word. A cut can
    /// also reuse the matching mouse release. Return whether it was accepted.
    pub(super) fn copy_text(
        &mut self,
        text: String,
        source: Option<CopySource>,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        if let Some(pending) = self.copying.pending.as_mut() {
            if let Some(CopySource::Cut(target)) = source {
                // Mouse release may have started exactly this copy.
                // Upgrade it in place, including a queued triple click.
                let latest = self
                    .copying
                    .next
                    .as_mut()
                    .map_or(&mut pending.source, |(_, waiting)| waiting);
                if matches!(*latest, Some(CopySource::Release(t) | CopySource::Cut(t)) if t == target)
                {
                    *latest = source;
                    return true;
                }
            }
            if matches!(
                source,
                None | Some(CopySource::Release(_) | CopySource::Cut(_))
            ) {
                self.copying.next = Some((text, source));
                return true;
            }
            self.clipboard_feedback("Copy already in progress", FLASH_DURATION);
            return false;
        }
        let chars = text.chars().count();
        if actions.try_send(Action::CopyText(text)).is_err() {
            self.clipboard_failure(source, "the worker's queue is full".into());
            return false;
        }
        self.copying.pending = Some(PendingCopy { chars, source });
        true
    }

    /// Report a copy the worker finished with Codex's states: copied with its size, sent to a
    /// terminal that may not have taken it, or failed, whose error `/debug` keeps. Ctrl+X's
    /// copy that went through says [`COPIED`] instead, as the upstream key does whichever way
    /// it copied. A confirmed explicit copy clears its selection. A copy that a newer selection
    /// waits to replace reports nothing but a failure's error, which `/debug` keeps.
    pub(super) fn copied(&mut self, result: Result<Delivery, String>) {
        let pending = self.copying.pending.take();
        if self.copying.next.is_some() {
            if let Err(error) = result {
                self.copying.last_error = Some(error);
            }
            return;
        }
        let source = pending.as_ref().and_then(|pending| pending.source);
        match result {
            Ok(_) if source == Some(CopySource::MessageKey) => {
                self.clipboard_feedback(COPIED, FLASH_DURATION);
            }
            Ok(Delivery::Clipboard) => {
                if let Some(CopySource::Cut(target)) = source
                    && self.draft_selection() == Some(target)
                    && self.draft_can_cut()
                {
                    self.editor.delete();
                    if self.editor.selection().is_none() {
                        self.refresh_completion();
                        self.copying.last_cut = Some(Instant::now());
                        self.clipboard_feedback("Cut to clipboard", FLASH_DURATION);
                        return;
                    }
                }
                let chars = pending.as_ref().map(|pending| pending.chars);
                let text = match chars {
                    Some(1) => "Copied 1 char".to_owned(),
                    Some(chars) => format!("Copied {chars} chars"),
                    None => "Copied".to_owned(),
                };
                self.clipboard_feedback(&text, FLASH_DURATION);
                match source {
                    Some(CopySource::Transcript) => self.selection.clear(),
                    Some(CopySource::Composer) => self.editor.clear_selection(),
                    Some(
                        CopySource::Command
                        | CopySource::MessageKey
                        | CopySource::Release(_)
                        | CopySource::Cut(_),
                    )
                    | None => {}
                }
            }
            Ok(Delivery::Terminal) => {
                self.clipboard_feedback(
                    if matches!(source, Some(CopySource::Cut(_))) {
                        "Copy sent to terminal · draft kept, paste to verify"
                    } else {
                        "Copy sent to terminal · paste to verify"
                    },
                    ERROR_FLASH_DURATION,
                );
            }
            Err(error) => self.clipboard_failure(source, error),
        }
    }

    /// Ctrl+X's upstream rule: in fullscreen, with `[ui] copy_on_select` off, it copies the
    /// selection, the transcript's or else the editor's, keeps it, and flashes [`COPIED`] once
    /// the copy went through. Returns `false` when that does not apply, and Ctrl+X copies the
    /// last assistant message instead. A selection with no copyable source
    /// still consumes the shortcut to protect the clipboard.
    pub(super) fn copy_selection_key(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        if !self.fullscreen || self.preferences.ui.copy_on_select {
            return false;
        }
        let rows = self.selection_rows();
        let text = self
            .selection
            .text(&rows)
            .or_else(|| self.editor.selected_text().map(str::to_owned));
        let Some(text) = text else {
            return self.selection.bounds().is_some();
        };
        self.copy_text(text, Some(CopySource::MessageKey), actions);
        true
    }

    /// Send the selection copy that waited for the last one, once that one is reported.
    pub(super) fn send_next_copy(&mut self, actions: &mpsc::Sender<Action>) {
        if self.copying.pending.is_none()
            && let Some((text, source)) = self.copying.next.take()
        {
            self.copy_text(text, source, actions);
        }
    }

    pub(super) fn cut_blocks_submit(&mut self) -> bool {
        let Some(target) = self.copying.cut_intent else {
            return false;
        };
        // Attaching a new chat can assign IDs without changing the
        // selection. Only deletion requires the full chat identity.
        if self.editor.selection_epoch() != Some(target.epoch) {
            self.copying.cut_intent = None;
            return false;
        }
        let cut = Some(CopySource::Cut(target));
        let pending = self
            .copying
            .pending
            .as_ref()
            .is_some_and(|p| p.source == cut)
            || self
                .copying
                .next
                .as_ref()
                .is_some_and(|(_, source)| *source == cut);
        let message = if pending {
            "Cut in progress · submit again when it finishes"
        } else {
            "Text still selected · retry Cut or move the cursor to keep it"
        };
        self.clipboard_feedback(message, FLASH_DURATION);
        true
    }

    fn draft_can_cut(&self) -> bool {
        #[cfg(any(test, feature = "native-secrets"))]
        if self.protected.reserved() {
            return false;
        }
        !self.public_input.blocked
            && self.view.editor_keys
            && self.screen == super::Screen::Chat
            && self.search.is_none()
            && !self.dialog_open()
            && !self.switching
            && !self.restoring_inputs
            && self.focus.is_none()
            && self.agent_panel.focus.is_none()
    }

    /// The keys a visible selection takes before the editor's: Cmd+C, Ctrl+Shift+C,
    /// Ctrl+Insert, and plain Ctrl+C copy it, and Esc drops it. Only while the editor is on
    /// screen taking keys: a dialog, the picker, search or Alt+O's focus keeps its own keys,
    /// and a transcript selection must show on screen too. Returns whether the key was taken.
    pub(super) fn selection_key(
        &mut self,
        key: crossterm::event::KeyEvent,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        use crossterm::event::{KeyCode, KeyModifiers};
        if !self.view.editor_keys || self.search.is_some() {
            return false;
        }
        let cancel = !self.menu_shown()
            && self
                .keymap
                .matches(crate::keymap::Action::AppInterrupt, &key);
        // Cancel a drag before release can enqueue a copy.
        let transcript = self.fullscreen
            && (self.has_visible_transcript_selection()
                || (cancel && self.selection.pressed && self.selection.bounds().is_some()));
        let composer = self.editor.selection().is_some();
        let last_cut = self.copying.last_cut.take();
        if !transcript && !composer {
            if key.code == KeyCode::Char('x')
                && key.modifiers == KeyModifiers::CONTROL
                && last_cut.is_some_and(|last| last.elapsed() < FLASH_DURATION)
                && self.keymap.first_match(crate::keymap::order::CHAT, &key)
                    == Some(crate::keymap::Action::AppMessageCopy)
            {
                self.copying.last_cut = Some(Instant::now());
                return true;
            }
            return false;
        }
        let modifiers = key.modifiers;
        // Respect a reassigned Ctrl+X and any configured Cmd+X.
        if !transcript
            && self.keymap.cuts_draft(&key)
            && let Some(target) = self.draft_selection()
        {
            if key.kind == crossterm::event::KeyEventKind::Press
                && self.draft_can_cut()
                && let Some(text) = self.editor.selected_text().map(str::to_owned)
            {
                self.composer_pointer.release();
                self.copying.cut_intent = Some(target);
                self.copy_text(text, Some(CopySource::Cut(target)), actions);
            }
            return true;
        }
        let plain = |expected: KeyModifiers| modifiers == expected;
        let copy = match key.code {
            KeyCode::Char('c') => {
                plain(KeyModifiers::SUPER) || plain(KeyModifiers::CONTROL | KeyModifiers::SHIFT)
            }
            KeyCode::Char('C') => {
                plain(KeyModifiers::CONTROL | KeyModifiers::SHIFT) || plain(KeyModifiers::CONTROL)
            }
            KeyCode::Insert => plain(KeyModifiers::CONTROL),
            _ => false,
        };
        if copy
            || self
                .keymap
                .matches(crate::keymap::Action::TuiInputCopy, &key)
        {
            let (text, source) = if transcript {
                let rows = self.selection_rows();
                (self.selection.text(&rows), CopySource::Transcript)
            } else {
                (
                    self.editor.selected_text().map(str::to_owned),
                    CopySource::Composer,
                )
            };
            if let Some(text) = text {
                self.copy_text(text, Some(source), actions);
            }
            return true;
        }
        if cancel {
            if transcript {
                self.selection.clear();
            } else {
                self.composer_pointer.release();
                self.editor.clear_selection();
            }
            return true;
        }
        false
    }

    /// When the pointer's timers next need the event loop: a flash ends or a drag held on the
    /// transcript's edge scrolls.
    pub(super) fn pointer_deadline(&self) -> Option<Instant> {
        let flashes = self.flashes.iter().map(|flash| flash.until);
        flashes
            .chain(self.selection.auto_scroll.map(|auto| auto.next))
            .min()
    }

    /// Run the pointer's timers that are due. Returns whether to redraw.
    pub(super) fn poll_pointer(&mut self, now: Instant) -> bool {
        let flashes = self.flashes.len();
        self.flashes.retain(|flash| flash.until > now);
        let expired = self.flashes.len() != flashes;
        self.auto_scroll(now) || expired
    }

    /// The upstream `autoScrollSelection`: scroll one row for each interval that passed and move the
    /// head to the pointer, or stop when the view cannot move. Returns whether to redraw.
    fn auto_scroll(&mut self, now: Instant) -> bool {
        let mut redraw = false;
        while let Some(auto) = self.selection.auto_scroll.filter(|auto| auto.next <= now) {
            let top = self.scroll.top();
            self.scroll.scroll_by(auto.direction);
            if self.scroll.top() == top {
                self.selection.auto_scroll = None;
                break;
            }
            redraw = true;
            if let Some(next) = &mut self.selection.auto_scroll {
                next.next += AUTO_SCROLL_INTERVAL;
            }
            if let Some(point) = self.document_point(auto.pointer.0, auto.pointer.1) {
                let rows = Rows::view(&self.view);
                self.selection.extend(point, &rows);
            }
        }
        redraw
    }

    /// Reverse the selected cells on screen. `top` is the first document row the frame shows.
    /// Upstream paints the selection after the scrollbar and the overlays, up to the transcript's
    /// right edge, so it covers transcript search's panel, the jump button and the scrollbar's
    /// cell too. Search highlights alone stop before the scrollbar.
    pub(super) fn draw_selection(&self, buffer: &mut Buffer, top: usize) {
        let Some(bounds) = self.selection.bounds() else {
            return;
        };
        let area = self.view.area;
        let width = usize::from(area.width);
        // Upstream composites the search panel into its rows' screen lines, which pads them to the
        // full width, so a blank row behind the panel is selected across.
        let panel = self
            .search
            .as_ref()
            .and_then(|_| super::search::overlay_rect(buffer.area));
        let rows = self.selection_rows();
        for y in 0..area.height {
            let row = top + usize::from(y);
            if row < bounds.0.row || row > bounds.1.row {
                continue;
            }
            let mut line = rows.screen_text(row, self.view.scrollbar);
            if panel.is_some_and(|panel| (panel.y..panel.bottom()).contains(&(area.y + y))) {
                let padding = width.saturating_sub(columns(&line));
                line.extend(std::iter::repeat_n(' ', padding));
            }
            let (from, to) = selected_columns(&line, row, bounds, 0, width);
            for x in from..to {
                buffer[(area.x + x as u16, area.y + y)]
                    .modifier
                    .insert(Modifier::REVERSED);
            }
        }
    }

    pub(super) fn flash_at(&self, column: u16, row: u16) -> bool {
        self.view
            .flashes
            .iter()
            .any(|rect| rect.contains(Position::new(column, row)))
    }

    /// The upstream `compositeFlashes`, the last layer of a frame: each flash takes a row from the top,
    /// right-aligned, as ` {text} ` in reverse video, cut to the width. Only the newest flashes
    /// that fit are shown.
    pub(super) fn draw_flashes(&mut self, buffer: &mut Buffer, area: Rect) {
        self.view.flashes.clear();
        // A copy still running shows last, until the worker reports it.
        let copying = self.copying.pending.as_ref().map(|_| "Copying…");
        let texts: Vec<&str> = self
            .flashes
            .iter()
            .map(|flash| flash.text.as_str())
            .chain(copying)
            .collect();
        let shown = texts.len().saturating_sub(usize::from(area.height));
        for (y, flash) in (area.y..).zip(&texts[shown..]) {
            let text = truncate(&format!(" {flash} "), usize::from(area.width), "");
            let width = text.width() as u16;
            if width == 0 {
                continue;
            }
            let x = area.right() - width;
            // A wide character cut by the flash's left edge leaves a blank cell.
            let mut start = x;
            if x > area.x && buffer[(x - 1, y)].symbol().width() > 1 {
                start -= 1;
                buffer[(start, y)].set_symbol(" ");
            }
            self.view
                .flashes
                .push(Rect::new(start, y, area.right() - start, 1));
            for column in x..area.right() {
                buffer[(column, y)].reset();
            }
            let style = Style::new().add_modifier(Modifier::REVERSED);
            buffer.set_stringn(x, y, &text, usize::from(width), style);
        }
    }

    pub(super) fn has_visible_transcript_selection(&self) -> bool {
        let shown = &self.view.shown;
        self.selection
            .bounds()
            .is_some_and(|(start, end)| start.row < shown.end && end.row >= shown.start)
            && !self.selection.pressed
    }

    /// A preview replacement moves the rows below it too. Cancel a press
    /// there (even before it has selection bounds). A drag entirely above
    /// it keeps the viewport in place, so the caller must skip its jump.
    pub(super) fn preserve_drag_before(&mut self, first: usize) -> bool {
        if self.selection.pressed
            && let (Some(anchor), Some(head)) = (self.selection.anchor, self.selection.head)
        {
            if anchor.row.max(head.row) < first {
                self.scroll.scroll_to(self.scroll.top(), true);
                return true;
            }
            self.selection.reset();
            self.pressed_link = None;
        }
        false
    }

    /// Clear the selection whenever the transcript is replaced rather than extended, as upstream does
    /// before it renders a session's entries again.
    pub(super) fn reset_selection(&mut self) {
        self.selection.reset();
    }

    /// Upstream drops the selection and its flashes before the terminal leaves fullscreen.
    pub(super) fn reset_pointer(&mut self) {
        self.hover_cell = None;
        self.selection.reset();
        self.composer_pointer = ComposerPointer::default();
        self.editor.clear_selection();
        self.flashes.clear();
    }
}

mod composer;
#[cfg(test)]
mod copy_tests;
#[cfg(test)]
mod tests;
