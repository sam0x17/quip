//! A small terminal for regular-mode tests. It applies what the inline writer
//! emits to scrollback plus a screen, the way an xterm-compatible terminal
//! does, so a test can check that the terminal shows exactly the document
//! after every update. Rows that scroll off the top cannot be rewritten:
//! cursor movement stops at the first screen row.

use super::{Inline, InlinePlan, write_rows};
use ratatui::text::Line;
use std::ops::Range;
use unicode_width::UnicodeWidthChar;

/// The SGR state a cell was printed or erased with, as the terminal sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pen {
    /// SGR parameters after 38 (`5;n` or `2;r;g;b`), or `None` for the default.
    pub(crate) fg: Option<Vec<u16>>,
    /// SGR parameters after 48, or `None` for the default.
    pub(crate) bg: Option<Vec<u16>>,
    /// Set attributes, by their SGR number (1 bold, 2 dim, 3 italic, ...).
    pub(crate) attributes: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Cell {
    /// The grapheme drawn here; empty for the second column of a wide one.
    pub(crate) text: String,
    pub(crate) pen: Pen,
}

impl Cell {
    fn blank(pen: Pen) -> Self {
        Self {
            text: " ".into(),
            pen,
        }
    }
}

pub(crate) type Row = Vec<Cell>;

/// Scrollback plus a `width` x `height` screen.
#[derive(Clone, Debug)]
pub(crate) struct Screen {
    width: usize,
    height: usize,
    scrollback: Vec<Row>,
    rows: Vec<Row>,
    row: usize,
    column: usize,
    pen: Pen,
    /// A row was filled to its last column; the next printable wraps.
    wrap: bool,
    pending: Vec<u8>,
}

impl Screen {
    pub(crate) fn new(width: u16, height: u16) -> Self {
        let (width, height) = (usize::from(width.max(1)), usize::from(height.max(1)));
        Self {
            width,
            height,
            scrollback: Vec::new(),
            rows: vec![blank_row(width, &Pen::default()); height],
            row: 0,
            column: 0,
            pen: Pen::default(),
            wrap: false,
            pending: Vec::new(),
        }
    }

    /// Apply terminal output. Panics on a sequence this model does not know,
    /// so a test never passes over output it cannot interpret.
    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
        let input = std::mem::take(&mut self.pending);
        let mut index = 0;
        while index < input.len() {
            match input[index] {
                0x1b => match csi(&input[index..]) {
                    Some((parameters, final_byte, length)) => {
                        self.control(&parameters, final_byte);
                        index += length;
                    }
                    None => {
                        self.pending = input[index..].to_vec();
                        return;
                    }
                },
                b'\r' => {
                    self.column = 0;
                    self.wrap = false;
                    index += 1;
                }
                b'\n' => {
                    self.line_feed();
                    index += 1;
                }
                byte if byte < 0x20 || byte == 0x7f => {
                    panic!("unexpected control byte {byte:#04x} in regular-mode output")
                }
                _ => {
                    let Some(length) = utf8_length(&input[index..]) else {
                        self.pending = input[index..].to_vec();
                        return;
                    };
                    let text = std::str::from_utf8(&input[index..index + length])
                        .expect("regular-mode output is UTF-8");
                    let character = text.chars().next().expect("one character");
                    self.print(character);
                    index += length;
                }
            }
        }
    }

    /// The rows above the cursor: scrollback, then the screen. After every
    /// inline update this is the document.
    pub(crate) fn document(&self) -> Vec<Row> {
        self.scrollback
            .iter()
            .chain(&self.rows[..self.row])
            .cloned()
            .collect()
    }

    /// The document rows as text, without trailing blanks.
    pub(crate) fn text(&self) -> Vec<String> {
        self.document().iter().map(|row| row_text(row)).collect()
    }

    /// Whether the cursor row and every row below it are empty.
    pub(crate) fn blank_from_cursor(&self) -> bool {
        self.rows[self.row..]
            .iter()
            .all(|row| row.iter().all(|cell| *cell == Cell::blank(Pen::default())))
    }

    fn print(&mut self, character: char) {
        let width = character.width().unwrap_or(0);
        if width == 0 {
            // Combining marks join the cell before the cursor.
            let column = self.column.saturating_sub(usize::from(!self.wrap));
            self.rows[self.row][column].text.push(character);
            return;
        }
        if self.wrap || self.column + width > self.width {
            self.column = 0;
            self.line_feed();
        }
        self.wrap = false;
        let pen = self.pen.clone();
        let cells = &mut self.rows[self.row][self.column..self.column + width];
        for (index, cell) in cells.iter_mut().enumerate() {
            *cell = Cell {
                text: if index == 0 {
                    character.to_string()
                } else {
                    String::new()
                },
                pen: pen.clone(),
            };
        }
        if self.column + width == self.width {
            self.column = self.width - 1;
            self.wrap = true;
        } else {
            self.column += width;
        }
    }

    fn line_feed(&mut self) {
        if self.row + 1 < self.height {
            self.row += 1;
            return;
        }
        let top = self.rows.remove(0);
        self.scrollback.push(top);
        self.rows.push(blank_row(self.width, &Pen::default()));
    }

    fn erase(&mut self, row: usize, columns: Range<usize>) {
        // Erased cells keep the current background, as xterm's BCE does.
        let pen = Pen {
            bg: self.pen.bg.clone(),
            ..Pen::default()
        };
        for cell in &mut self.rows[row][columns] {
            *cell = Cell::blank(pen.clone());
        }
    }

    fn control(&mut self, parameters: &[Option<u16>], final_byte: u8) {
        let count = || usize::from(parameters.first().copied().flatten().unwrap_or(1).max(1));
        if final_byte != b'm' {
            self.wrap = false;
        }
        match final_byte {
            b'A' => self.row = self.row.saturating_sub(count()),
            b'B' => self.row = (self.row + count()).min(self.height - 1),
            b'G' => self.column = (count() - 1).min(self.width - 1),
            b'H' => {
                let at = |index: usize| {
                    usize::from(parameters.get(index).copied().flatten().unwrap_or(1).max(1)) - 1
                };
                self.row = at(0).min(self.height - 1);
                self.column = at(1).min(self.width - 1);
            }
            b'J' => match parameters.first().copied().flatten().unwrap_or(0) {
                0 => {
                    self.erase(self.row, self.column..self.width);
                    for row in self.row + 1..self.height {
                        self.erase(row, 0..self.width);
                    }
                }
                2 => {
                    for row in 0..self.height {
                        self.erase(row, 0..self.width);
                    }
                }
                3 => self.scrollback.clear(),
                mode => panic!("unsupported erase-in-display mode {mode}"),
            },
            b'K' => match parameters.first().copied().flatten().unwrap_or(0) {
                0 => self.erase(self.row, self.column..self.width),
                mode => panic!("unsupported erase-in-line mode {mode}"),
            },
            b'm' => self.sgr(parameters),
            other => panic!("unsupported control sequence ending in {:?}", other as char),
        }
    }

    fn sgr(&mut self, parameters: &[Option<u16>]) {
        let parameters: Vec<u16> = if parameters.is_empty() {
            vec![0]
        } else {
            parameters.iter().map(|value| value.unwrap_or(0)).collect()
        };
        let mut index = 0;
        while index < parameters.len() {
            let code = parameters[index];
            match code {
                0 => self.pen = Pen::default(),
                1..=9 => self.pen.attributes |= 1 << code,
                21 => self.pen.attributes &= !(1 << 1),
                22 => self.pen.attributes &= !((1 << 1) | (1 << 2)),
                23..=29 => self.pen.attributes &= !(1 << (code - 20)),
                30..=37 => self.pen.fg = Some(vec![5, code - 30]),
                90..=97 => self.pen.fg = Some(vec![5, code - 90 + 8]),
                39 => self.pen.fg = None,
                40..=47 => self.pen.bg = Some(vec![5, code - 40]),
                100..=107 => self.pen.bg = Some(vec![5, code - 100 + 8]),
                49 => self.pen.bg = None,
                38 | 48 => {
                    let length = match parameters.get(index + 1) {
                        Some(5) => 2,
                        Some(2) => 4,
                        other => panic!("unsupported extended color {other:?}"),
                    };
                    let color = parameters
                        .get(index + 1..index + 1 + length)
                        .expect("complete extended color")
                        .to_vec();
                    if code == 38 {
                        self.pen.fg = Some(color);
                    } else {
                        self.pen.bg = Some(color);
                    }
                    index += length;
                }
                other => panic!("unsupported SGR parameter {other}"),
            }
            index += 1;
        }
    }
}

/// Regular mode driven by the same planner and writer as the terminal guard,
/// with its output applied to a model terminal instead of standard output.
pub(crate) struct Replay {
    width: u16,
    height: u16,
    inline: Inline,
    pub(crate) screen: Screen,
    /// Shell rows printed before the document, as when Quip starts below a
    /// prompt.
    prompt: usize,
    /// The first row the last draw changed, if it changed any.
    changed: Option<usize>,
}

impl Replay {
    pub(crate) fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            inline: Inline::default(),
            screen: Screen::new(width, height),
            prompt: 0,
            changed: None,
        }
    }

    /// A replay whose document starts below `rows` shell rows.
    fn below_prompt(width: u16, height: u16, rows: usize) -> Self {
        let mut replay = Self::new(width, height);
        for index in 0..rows {
            replay
                .screen
                .feed(format!("$ shell {index}\r\n").as_bytes());
        }
        replay.prompt = rows;
        replay
    }

    /// How many rows the terminal holds for the document: those in
    /// scrollback and on the screen above the cursor, after the shell rows.
    pub(crate) fn shown_rows(&self) -> usize {
        self.screen.scrollback.len() + self.screen.row - self.prompt
    }

    /// How many of those rows are on the screen; the cursor can reach only
    /// them.
    pub(crate) fn rows_on_screen(&self) -> usize {
        self.screen.row.min(self.shown_rows())
    }

    /// Draw `lines` as `TerminalGuard::draw_inline` would and return its plan.
    pub(crate) fn draw(&mut self, lines: Vec<Line<'static>>) -> InlinePlan {
        self.changed = first_change(&self.inline.previous, &lines);
        let mut output = Vec::new();
        let plan = self
            .inline
            .draw(&mut output, self.width, self.height, lines)
            .expect("writing to memory");
        self.screen.feed(&output);
        plan
    }

    /// Whether scrollback plus screen show exactly `lines`, with the styles
    /// a fresh print of them would have, and nothing below the cursor.
    pub(crate) fn check(&self, lines: &[Line<'static>]) -> Result<(), String> {
        let expected = printed(self.width, lines);
        let shown = self.screen.document().split_off(self.prompt);
        if shown != expected {
            let text = |rows: &[Row]| rows.iter().map(|row| row_text(row)).collect::<Vec<_>>();
            let (expected, shown) = (text(&expected), text(&shown));
            let first = expected
                .iter()
                .zip(&shown)
                .position(|(expected, shown)| expected != shown)
                .unwrap_or(expected.len().min(shown.len()));
            return Err(format!(
                "the terminal does not show the document: {} rows expected, {} shown; \
                 first difference at row {first} (text may match while styles differ)\n\
                 expected: {:?}\nshown:    {:?}",
                expected.len(),
                shown.len(),
                expected.get(first),
                shown.get(first),
            ));
        }
        if !self.screen.blank_from_cursor() {
            return Err("rows below the document are not blank".into());
        }
        Ok(())
    }

    pub(crate) fn assert_shows(&self, lines: &[Line<'static>]) {
        if let Err(problem) = self.check(lines) {
            panic!("{problem}");
        }
    }

    /// Whether the document rows on the screen above the cursor, at most
    /// `height - 1`, are the last rows of `lines`, with nothing below the
    /// cursor, and include every row from the last draw's first change on,
    /// as many as fit. This holds even after a change above the window left
    /// stale rows in scrollback: the cursor never drifts from the
    /// document's end, and a change never stays off a screen with room.
    pub(crate) fn check_screen(&self, lines: &[Line<'static>]) -> Result<(), String> {
        let on_screen = self.rows_on_screen();
        let fits = lines.len().min(usize::from(self.height.saturating_sub(1)));
        if let Some(first) = self.changed {
            let changed = (lines.len() - first).min(fits);
            if on_screen < changed {
                return Err(format!(
                    "the change from row {first} is off the screen: {on_screen} rows shown, \
                     {changed} changed rows fit"
                ));
            }
        }
        // Rows print independently, so the tail prints as the whole would.
        let expected = printed(self.width, &lines[lines.len().saturating_sub(on_screen)..]);
        let shown = &self.screen.rows[self.screen.row - on_screen..self.screen.row];
        if on_screen > fits || shown != expected {
            let text = |rows: &[Row]| rows.iter().map(|row| row_text(row)).collect::<Vec<_>>();
            return Err(format!(
                "the screen does not end with the document: {on_screen} rows shown, \
                 at most {fits} fit\nexpected tail: {:?}\nshown:         {:?}",
                text(&expected),
                text(shown),
            ));
        }
        if !self.screen.blank_from_cursor() {
            return Err("rows below the document are not blank".into());
        }
        Ok(())
    }
}

/// The rows `lines` produce when printed once on a terminal tall enough
/// that nothing scrolls.
fn printed(width: u16, lines: &[Line<'static>]) -> Vec<Row> {
    let mut output = Vec::new();
    write_rows(&mut output, width, lines).expect("writing to memory");
    let height = u16::try_from(lines.len() + 1).expect("test documents fit in u16 rows");
    let mut screen = Screen::new(width, height);
    screen.feed(&output);
    screen.document()
}

/// The first row where `new` differs from `old`, if it does.
fn first_change(old: &[Line<'static>], new: &[Line<'static>]) -> Option<usize> {
    (old != new).then(|| {
        old.iter()
            .zip(new)
            .take_while(|(old, new)| old == new)
            .count()
    })
}

fn blank_row(width: usize, pen: &Pen) -> Row {
    vec![Cell::blank(pen.clone()); width]
}

fn row_text(row: &[Cell]) -> String {
    row.iter()
        .map(|cell| cell.text.as_str())
        .collect::<String>()
        .trim_end()
        .to_owned()
}

/// A complete `ESC [ ... final` sequence at the start of `input`: its numeric
/// parameters, final byte and length. `None` asks for more input.
fn csi(input: &[u8]) -> Option<(Vec<Option<u16>>, u8, usize)> {
    match input.get(1) {
        None => return None,
        Some(b'[') => {}
        Some(other) => panic!("unsupported escape sequence ESC {:?}", *other as char),
    }
    let end = input[2..]
        .iter()
        .position(|byte| (0x40..=0x7e).contains(byte))?
        + 2;
    let body = std::str::from_utf8(&input[2..end]).expect("ASCII parameters");
    assert!(
        body.bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b';'),
        "unsupported control parameters {body:?}"
    );
    let parameters = if body.is_empty() {
        Vec::new()
    } else {
        body.split(';').map(|part| part.parse().ok()).collect()
    };
    Some((parameters, input[end], end + 1))
}

fn utf8_length(input: &[u8]) -> Option<usize> {
    let length = match input[0] {
        byte if byte < 0x80 => 1,
        byte if byte >> 5 == 0b110 => 2,
        byte if byte >> 4 == 0b1110 => 3,
        _ => 4,
    };
    (input.len() >= length).then_some(length)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{
        style::{Color, Modifier, Style},
        text::Span,
    };

    fn lines(rows: impl IntoIterator<Item = String>) -> Vec<Line<'static>> {
        rows.into_iter().map(Line::raw).collect()
    }

    fn numbered(count: usize, label: &str) -> Vec<Line<'static>> {
        lines((0..count).map(|index| format!("{label} {index:03}")))
    }

    #[test]
    fn the_model_scrolls_rows_into_scrollback_and_keeps_styles() {
        let mut screen = Screen::new(10, 3);
        screen.feed(b"one\r\ntwo\r\n\x1b[38;5;9mred\x1b[0m\r\nfour\r\n");
        assert_eq!(screen.text(), ["one", "two", "red", "four"]);
        assert_eq!(screen.scrollback.len(), 2);
        let red = &screen.document()[2][0];
        assert_eq!(red.pen.fg, Some(vec![5, 9]));
        assert_eq!(red.pen.attributes, 0);
        // The cursor cannot climb into scrollback.
        screen.feed(b"\x1b[9A\x1b[1GX\x1b[9B");
        assert_eq!(screen.text(), ["one", "two", "Xed", "four"]);
        // Clearing the screen and scrollback leaves an empty document.
        screen.feed(b"\x1b[2J\x1b[3J\x1b[H");
        assert!(screen.text().is_empty());
        assert!(screen.blank_from_cursor());
    }

    #[test]
    fn the_model_erases_with_the_background_and_measures_wide_characters() {
        let mut screen = Screen::new(6, 3);
        screen.feed("界a\x1b[48;2;1;2;3m\x1b[K\x1b[0m\r\n".as_bytes());
        let row = &screen.document()[0];
        assert_eq!(row_text(row), "界a");
        assert_eq!(row[1].text, "");
        assert_eq!(row[3].pen.bg, Some(vec![2, 1, 2, 3]));
        assert_eq!(row[3].pen.fg, None);
        // A row filled to the last column waits to wrap until printing resumes.
        screen.feed(b"abcdef\r\nnext\r\n");
        assert_eq!(screen.text(), ["界a", "abcdef", "next"]);
    }

    #[test]
    fn appending_and_streaming_rows_keep_the_terminal_equal_to_the_document() {
        let mut replay = Replay::new(40, 8);
        let mut document = Vec::new();
        for step in 0..30 {
            document.push(Line::raw(format!("row {step}")));
            // The dock below the transcript changes with every update.
            let mut shown = document.clone();
            shown.push(Line::styled(
                format!("dock {step}"),
                Style::new().fg(Color::Indexed(4)),
            ));
            shown.push(Line::raw("────"));
            replay.draw(shown.clone());
            replay.assert_shows(&shown);
        }
    }

    #[test]
    fn in_place_changes_repaint_only_changed_rows_inside_the_window() {
        let mut replay = Replay::new(30, 6);
        let mut document = numbered(20, "line");
        replay.draw(document.clone());
        document[17] = Line::from(vec![
            Span::raw("line "),
            Span::styled("017", Style::new().add_modifier(Modifier::BOLD)),
        ]);
        document[19] = Line::raw("line 019 edited");
        assert_eq!(
            replay.draw(document.clone()),
            InlinePlan::InPlace(vec![17, 19])
        );
        replay.assert_shows(&document);
        assert_eq!(replay.screen.document()[17][5].pen.attributes, 1 << 1);
        assert_eq!(replay.draw(document.clone()), InlinePlan::Unchanged);
        replay.assert_shows(&document);
    }

    #[test]
    fn rows_inserted_and_removed_inside_the_window_reprint_from_the_first_change() {
        let mut replay = Replay::new(30, 10);
        let mut document = numbered(30, "line");
        replay.draw(document.clone());
        document.insert(27, Line::raw("inserted"));
        assert_eq!(
            replay.draw(document.clone()),
            InlinePlan::From {
                rewind: 3,
                from: 27
            }
        );
        replay.assert_shows(&document);
        document.truncate(25);
        replay.draw(document.clone());
        replay.assert_shows(&document);
        document.extend(numbered(12, "tail"));
        replay.draw(document.clone());
        replay.assert_shows(&document);
    }

    /// Today's planner cannot reach rows above the rewind window, which is
    /// the gap Pi's full reprint closes: the change reaches only the visible
    /// rows and the scrollback keeps the old row.
    #[test]
    fn a_change_above_the_rewind_window_leaves_scrollback_unchanged() {
        let mut replay = Replay::new(30, 6);
        let mut document = numbered(20, "line");
        replay.draw(document.clone());
        document[2] = Line::raw("line 002 edited");
        document.push(Line::raw("appended"));
        assert_eq!(
            replay.draw(document.clone()),
            InlinePlan::From {
                rewind: 5,
                from: 15
            }
        );
        assert_eq!(replay.screen.text()[2], "line 002");
        assert!(replay.check(&document).is_err());
        replay.check_screen(&document).unwrap();
        // The same change made in place, at the same length, is dropped too.
        let mut replay = Replay::new(30, 6);
        let mut document = numbered(20, "line");
        replay.draw(document.clone());
        document[2] = Line::raw("line 002 edited");
        assert_eq!(
            replay.draw(document.clone()),
            InlinePlan::InPlace(Vec::new())
        );
        assert!(replay.check(&document).is_err());
    }

    /// After the document shrinks, the rows above the cursor are fewer than
    /// `height - 1`; the planner rewinds only over them.
    #[test]
    fn a_shrunken_document_rewinds_only_over_the_rows_left_on_screen() {
        let shrunken = || {
            let mut replay = Replay::new(30, 8);
            let mut document = numbered(20, "line");
            replay.draw(document.clone());
            document.truncate(17);
            assert_eq!(
                replay.draw(document.clone()),
                InlinePlan::From {
                    rewind: 3,
                    from: 17
                }
            );
            replay.assert_shows(&document);
            assert_eq!(replay.rows_on_screen(), 4);
            (replay, document)
        };

        // Changes among the four rows left on screen are drawn exactly.
        let (mut replay, mut document) = shrunken();
        document[15] = Line::raw("line 015 edited");
        assert_eq!(replay.draw(document.clone()), InlinePlan::InPlace(vec![15]));
        replay.assert_shows(&document);
        document.insert(14, Line::raw("inserted"));
        assert_eq!(
            replay.draw(document.clone()),
            InlinePlan::From {
                rewind: 3,
                from: 14
            }
        );
        replay.assert_shows(&document);

        // Row 11 is within `height - 1` of the end but already in
        // scrollback, where it stays (P5). The screen has room, so the
        // document is printed again from row 11 below the rows in
        // scrollback, and the edit shows; the cursor stays at the end.
        let (mut replay, mut document) = shrunken();
        document[11] = Line::raw("line 011 edited");
        assert_eq!(
            replay.draw(document.clone()),
            InlinePlan::From {
                rewind: 4,
                from: 11
            }
        );
        replay.check_screen(&document).unwrap();
        assert_eq!(replay.rows_on_screen(), 6);
        let mut shown: Vec<String> = vec!["line 011".into(), "line 012".into()];
        shown.extend(document[11..].iter().map(ToString::to_string));
        assert_eq!(replay.screen.text()[11..], shown);
        // Later changes inside the window are drawn where they stand.
        document[16] = Line::raw("line 016 edited");
        assert_eq!(replay.draw(document.clone()), InlinePlan::InPlace(vec![16]));
        replay.check_screen(&document).unwrap();
        document.extend(numbered(3, "tail"));
        replay.draw(document.clone());
        replay.check_screen(&document).unwrap();

        // An insertion there is printed the same way.
        let (mut replay, mut document) = shrunken();
        document.insert(12, Line::raw("inserted"));
        assert_eq!(
            replay.draw(document.clone()),
            InlinePlan::From {
                rewind: 4,
                from: 12
            }
        );
        replay.check_screen(&document).unwrap();
        assert_eq!(replay.rows_on_screen(), 6);
    }

    /// When a shrink removes the rows on screen and more, nothing of the new
    /// document would be left on screen; the planner prints its last
    /// screenful instead of leaving the screen blank, and later edits to it
    /// are drawn.
    #[test]
    fn a_shrink_above_the_window_leaves_the_end_on_screen() {
        let mut replay = Replay::new(30, 8);
        let mut document = numbered(40, "line");
        replay.draw(document.clone());
        document.truncate(20);
        document[5] = Line::raw("line 005 edited");
        assert_eq!(
            replay.draw(document.clone()),
            InlinePlan::From {
                rewind: 7,
                from: 13
            }
        );
        replay.check_screen(&document).unwrap();
        assert_eq!(replay.rows_on_screen(), 7);
        document[18] = Line::raw("line 018 edited");
        assert_eq!(replay.draw(document.clone()), InlinePlan::InPlace(vec![18]));
        replay.check_screen(&document).unwrap();
    }

    /// A lower terminal keeps fewer rows on screen, so the window shrinks
    /// with the height.
    #[test]
    fn the_window_never_exceeds_the_height() {
        let mut inline = Inline::default();
        let mut document = numbered(10, "line");
        inline
            .draw(&mut Vec::new(), 30, 6, document.clone())
            .unwrap();
        document[7] = Line::raw("line 007 edited");
        assert_eq!(inline.plan(30, 6, &document), InlinePlan::InPlace(vec![7]));
        assert_eq!(inline.plan(30, 4, &document), InlinePlan::InPlace(vec![7]));
        assert_eq!(
            inline.plan(30, 3, &document),
            InlinePlan::InPlace(Vec::new())
        );
        document[7] = Line::raw("line 007");
        document.push(Line::raw("appended"));
        assert_eq!(
            inline.plan(30, 3, &document),
            InlinePlan::From {
                rewind: 0,
                from: 10
            }
        );
    }

    /// A small deterministic generator, so a failing seed can be replayed.
    struct Random(u64);

    impl Random {
        fn below(&mut self, bound: usize) -> usize {
            // xorshift64
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % bound.max(1) as u64) as usize
        }
    }

    /// A row with a new label, sometimes as wide as the terminal or wider,
    /// and sometimes with a background that its erase must keep.
    fn fresh(random: &mut Random, label: &mut usize, width: usize) -> Line<'static> {
        *label += 1;
        let mut text = format!("row {label:04} ");
        let length = text.len() + random.below(width + 4 - text.len());
        while text.len() < length {
            text.push('.');
        }
        match random.below(3) {
            0 => Line::raw(text),
            1 => Line::styled(text, Style::new().bg(Color::Rgb(27, 49, 25))),
            _ => Line::from(vec![
                Span::styled(text, Style::new().fg(Color::Indexed(4)).bold()),
                Span::raw("x"),
            ]),
        }
    }

    /// Random appends, edits, insertions, removals and truncations, mostly
    /// inside the window and sometimes above it, below a shell prompt of
    /// random height. After every draw the screen ends with the document and
    /// shows its changed rows, as many as fit, and the planner's count of
    /// rows on screen matches the terminal's. Until a change lands above the
    /// window the terminal shows exactly the document.
    #[test]
    fn random_updates_keep_the_screen_on_the_document() {
        const WIDTH: u16 = 24;
        for seed in 1..=300_u64 {
            let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let height = 3 + random.below(8) as u16;
            let prompt = random.below(usize::from(height) + 3);
            let mut replay = Replay::below_prompt(WIDTH, height, prompt);
            let mut document: Vec<Line<'static>> = Vec::new();
            let mut label = 0;
            let mut exact = true;
            for step in 0..40 {
                let before = document.clone();
                let length = document.len();
                let window = replay.rows_on_screen();
                let low = if random.below(8) == 0 {
                    0
                } else {
                    length.saturating_sub(window)
                };
                let at = low + random.below(length - low + 1);
                let count = 1 + random.below(10);
                let width = usize::from(WIDTH);
                match random.below(5) {
                    0 => {
                        for _ in 0..count {
                            let row = fresh(&mut random, &mut label, width);
                            document.insert(at, row);
                        }
                    }
                    1 => {
                        document.drain(at..(at + count).min(length));
                    }
                    2 => document.truncate(at),
                    3 => {
                        for (offset, row) in document[at..].iter_mut().enumerate() {
                            if offset == 0 || random.below(3) == 0 {
                                *row = fresh(&mut random, &mut label, width);
                            }
                        }
                    }
                    _ => {
                        if at < length {
                            document[at] = fresh(&mut random, &mut label, width);
                        }
                        for _ in 0..count {
                            let row = fresh(&mut random, &mut label, width);
                            document.push(row);
                        }
                    }
                }
                let plan = replay.draw(document.clone());
                let context = format!(
                    "seed {seed}, step {step}, {WIDTH}x{height} below {prompt} rows, {plan:?}"
                );
                if let Err(problem) = replay.check_screen(&document) {
                    panic!("{context}: {problem}");
                }
                assert_eq!(
                    replay.inline.on_screen,
                    replay.rows_on_screen(),
                    "{context}: rows on screen"
                );
                exact &= first_change(&before, &document)
                    .is_none_or(|first| first >= length.saturating_sub(window));
                if exact && let Err(problem) = replay.check(&document) {
                    panic!("{context}: {problem}");
                }
            }
        }
    }

    #[test]
    fn a_width_change_reprints_the_window_without_a_prefix() {
        let mut inline = Inline::default();
        let document = numbered(10, "line");
        inline
            .draw(&mut Vec::new(), 40, 6, document.clone())
            .unwrap();
        assert_eq!(
            inline.plan(30, 6, &document),
            InlinePlan::From { rewind: 5, from: 5 }
        );
        assert_eq!(inline.plan(40, 6, &document), InlinePlan::Unchanged);
    }
}
