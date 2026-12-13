//! A small terminal for regular-mode tests. It applies what the inline writer
//! emits to scrollback plus a screen, the way an xterm-compatible terminal
//! does, so a test can check that the terminal shows exactly the document
//! after every update. Rows that scroll off the top cannot be rewritten:
//! cursor movement stops at the first screen row. It also keeps the kitty images the output
//! shows, which scroll with their rows, and the iTerm2 images it draws into the screen's cells,
//! which go when any of their cells is erased or written over.

use super::{Inline, InlinePlan, RowImage, write_rows};
use ratatui::text::Line;
use std::{collections::HashMap, ops::Range};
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

/// A kitty image on the terminal: its ID, the row, counted from the first scrollback row, and
/// column of its top left cell, and its size in cells.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Image {
    pub(crate) id: u32,
    pub(crate) row: usize,
    pub(crate) column: usize,
    pub(crate) columns: u16,
    pub(crate) rows: u16,
}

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
    /// Synchronized output (mode 2026) is on.
    synchronized: bool,
    pending: Vec<u8>,
    images: Vec<Image>,
    /// An image whose data is still arriving in chunks.
    sending: Option<Image>,
    /// iTerm2 images drawn into the screen's cells, with ID 0.
    cell_images: Vec<Image>,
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
            synchronized: false,
            pending: Vec::new(),
            images: Vec::new(),
            sending: None,
            cell_images: Vec::new(),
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
                0x1b if input.get(index + 1) == Some(&b'_') => {
                    let Some(length) = input[index + 2..]
                        .windows(2)
                        .position(|pair| pair == b"\x1b\\")
                    else {
                        self.pending = input[index..].to_vec();
                        return;
                    };
                    let body = std::str::from_utf8(&input[index + 2..index + 2 + length])
                        .expect("ASCII graphics commands");
                    self.graphics(body);
                    index += length + 4;
                }
                0x1b if input.get(index + 1) == Some(&b']') => {
                    let Some(length) = input[index + 2..].iter().position(|&byte| byte == 0x07)
                    else {
                        self.pending = input[index..].to_vec();
                        return;
                    };
                    let body = std::str::from_utf8(&input[index + 2..index + 2 + length])
                        .expect("ASCII operating system commands");
                    self.operating_system_command(body);
                    index += length + 3;
                }
                0x1b => match csi(&input[index..]) {
                    Some((true, parameters, final_byte, length)) => {
                        self.mode(&parameters, final_byte);
                        index += length;
                    }
                    Some((false, parameters, final_byte, length)) => {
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

    /// Apply a kitty graphics command: an image sent and shown at the cursor, which stays where
    /// it is, replacing any image with its ID, or the deletion of one image by ID.
    fn graphics(&mut self, body: &str) {
        let body = body.strip_prefix('G').expect("a kitty graphics command");
        let controls = body.split(';').next().unwrap_or_default();
        let keys: HashMap<&str, &str> = controls
            .split(',')
            .map(|pair| pair.split_once('=').expect("key=value controls"))
            .collect();
        let more = keys.get("m") == Some(&"1");
        if let Some(image) = self.sending.take() {
            assert_eq!(keys.len(), 1, "a later chunk names only m: {controls}");
            if more {
                self.sending = Some(image);
            } else {
                self.show(image);
            }
            return;
        }
        let number = |key: &str| -> u32 {
            keys.get(key)
                .unwrap_or_else(|| panic!("{key} missing from {controls}"))
                .parse()
                .expect("a number")
        };
        match keys.get("a").copied() {
            Some("T") => {
                assert_eq!(
                    keys.get("C"),
                    Some(&"1"),
                    "the cursor must stay: {controls}"
                );
                assert_eq!(keys.get("q"), Some(&"2"), "the terminal must not answer");
                let image = Image {
                    id: number("i"),
                    row: self.scrollback.len() + self.row,
                    column: self.column,
                    columns: number("c") as u16,
                    rows: number("r") as u16,
                };
                if more {
                    self.sending = Some(image);
                } else {
                    self.show(image);
                }
            }
            Some("d") => {
                assert_eq!(
                    keys.get("d"),
                    Some(&"I"),
                    "only deletions by ID: {controls}"
                );
                let id = number("i");
                self.images.retain(|image| image.id != id);
            }
            other => panic!("unsupported graphics action {other:?}"),
        }
    }

    /// Apply an operating system command ended by BEL. Only iTerm2's inline images are known,
    /// sized in cells as Quip sends them: one is drawn down from the cursor over the rows its
    /// `height` names and leaves the cursor on its last row, after its columns. As iTerm2 does, an
    /// image wider than the columns left on the row is narrowed to them and loses rows in
    /// proportion, and one taller than 255 rows is cut to 255.
    fn operating_system_command(&mut self, body: &str) {
        let file = body
            .strip_prefix("1337;File=")
            .unwrap_or_else(|| panic!("unsupported operating system command {body:?}"));
        let (arguments, payload) = file.split_once(':').expect("File= arguments, then data");
        let arguments: HashMap<&str, &str> = arguments
            .split(';')
            .map(|pair| pair.split_once('=').expect("key=value arguments"))
            .collect();
        assert_eq!(arguments.get("inline"), Some(&"1"), "{arguments:?}");
        use base64::Engine;
        let data = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .expect("base64 image data");
        assert_eq!(
            arguments.get("size").map(|size| size.parse::<usize>()),
            Some(Ok(data.len())),
            "size names the decoded bytes: {arguments:?}"
        );
        let cells = |key: &str| -> usize {
            arguments
                .get(key)
                .and_then(|value| value.parse().ok())
                .unwrap_or_else(|| panic!("{key} in cells: {arguments:?}"))
        };
        let (mut columns, mut rows) = (cells("width").max(1), cells("height").max(1));
        let room = self.width - self.column;
        if columns > room {
            rows = (rows * room / columns).max(1);
            columns = room;
        }
        rows = rows.min(255);
        let (row, column) = (self.scrollback.len() + self.row, self.column);
        for line in 0..rows {
            if line > 0 {
                self.line_feed();
            }
            let at = self.scrollback.len() + self.row;
            self.cell_images
                .retain(|image| !covers(image, at, column..column + columns));
        }
        self.cell_images.push(Image {
            id: 0,
            row,
            column,
            columns: columns as u16,
            rows: rows as u16,
        });
        self.column = (column + columns).min(self.width - 1);
        self.wrap = false;
    }

    /// The iTerm2 images drawn into the cells, by row.
    pub(crate) fn cell_images(&self) -> Vec<Image> {
        let mut images = self.cell_images.clone();
        images.sort();
        images
    }

    /// Take the iTerm2 images out of screen row `row`'s `columns`, which are written over.
    fn overwrite(&mut self, row: usize, columns: Range<usize>) {
        let at = self.scrollback.len() + row;
        self.cell_images
            .retain(|image| !covers(image, at, columns.clone()));
    }

    fn show(&mut self, image: Image) {
        self.images.retain(|shown| shown.id != image.id);
        self.images.push(image);
    }

    /// The images shown, by row.
    pub(crate) fn images(&self) -> Vec<Image> {
        let mut images = self.images.clone();
        images.sort();
        images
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
        self.overwrite(self.row, self.column..self.column + width);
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
        self.overwrite(row, columns.clone());
        // Erased cells keep the current background, as xterm's BCE does.
        let pen = Pen {
            bg: self.pen.bg.clone(),
            ..Pen::default()
        };
        for cell in &mut self.rows[row][columns] {
            *cell = Cell::blank(pen.clone());
        }
    }

    /// A private mode. Synchronized output (2026) only defers what the
    /// screen shows until it ends, so it changes nothing here, but every
    /// update that begins one must end it.
    fn mode(&mut self, parameters: &[Option<u16>], final_byte: u8) {
        match (parameters, final_byte) {
            ([Some(2026)], b'h') => {
                assert!(!self.synchronized, "synchronized output begun twice");
                self.synchronized = true;
            }
            ([Some(2026)], b'l') => {
                assert!(
                    self.synchronized,
                    "synchronized output ended before it began"
                );
                self.synchronized = false;
            }
            _ => panic!(
                "unsupported private mode {parameters:?} {:?}",
                final_byte as char
            ),
        }
    }

    /// Whether synchronized output was begun and not yet ended.
    pub(crate) fn synchronizing(&self) -> bool {
        self.synchronized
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
                3 => {
                    // Images in scrollback go with it.
                    let gone = self.scrollback.len();
                    for images in [&mut self.images, &mut self.cell_images] {
                        images.retain(|image| image.row >= gone);
                        for image in images.iter_mut() {
                            image.row -= gone;
                        }
                    }
                    self.scrollback.clear();
                }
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
        self.draw_images(lines, Vec::new())
    }

    /// Draw `lines` with `images` on their first rows, as `TerminalGuard::draw_inline_linked`
    /// would, and return its plan.
    pub(crate) fn draw_images(
        &mut self,
        lines: Vec<Line<'static>>,
        images: Vec<Option<RowImage>>,
    ) -> InlinePlan {
        self.changed = first_change(&self.inline.previous, &lines);
        let mut output = Vec::new();
        let plan = self
            .inline
            .draw_linked(
                &mut output,
                self.width,
                self.height,
                lines,
                Vec::new(),
                images,
            )
            .expect("writing to memory");
        self.screen.feed(&output);
        assert!(
            !self.screen.synchronizing(),
            "{plan:?} left synchronized output on"
        );
        // Everything an update writes, the deletes of the kitty images it writes over
        // included, is inside its one synchronized update.
        assert!(
            plan == InlinePlan::Unchanged || output.starts_with(b"\x1b[?2026h"),
            "{plan:?} wrote before its synchronized update: {:?}",
            String::from_utf8_lossy(&output)
        );
        if plan == InlinePlan::Full {
            // A full render clears the shell rows with the rest.
            self.prompt = 0;
        }
        plan
    }

    /// Resize the terminal to `width` x `height`. Terminals differ in what
    /// they keep and reflow, so the model keeps only the scrollback and
    /// fills the new screen with rows the next draw must clear: a full
    /// render, which takes a document on both sides of the resize.
    pub(crate) fn resize(&mut self, width: u16, height: u16) {
        let mut screen = Screen::new(width, height);
        for _ in 1..height {
            screen.feed(b"stale\r\n");
        }
        screen.scrollback = std::mem::take(&mut self.screen.scrollback);
        self.screen = screen;
        // Where the shell rows end is unknown until a full render clears them.
        self.prompt = 0;
        (self.width, self.height) = (width, height);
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

    /// The images the terminal shows, with their rows counted from the document's first.
    pub(crate) fn images(&self) -> Vec<Image> {
        self.screen
            .images()
            .into_iter()
            .map(|image| Image {
                row: image.row - self.prompt,
                ..image
            })
            .collect()
    }

    /// The iTerm2 images the terminal shows, with their rows counted from the document's
    /// first.
    pub(crate) fn cell_images(&self) -> Vec<Image> {
        self.screen
            .cell_images()
            .into_iter()
            .map(|image| Image {
                row: image.row - self.prompt,
                ..image
            })
            .collect()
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
    write_rows(&mut output, width, lines, &[]).expect("writing to memory");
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

/// Whether `image` covers any of `columns` on row `row`, counted from the first scrollback row.
fn covers(image: &Image, row: usize, columns: Range<usize>) -> bool {
    (image.row..image.row + usize::from(image.rows)).contains(&row)
        && columns.start < image.column + usize::from(image.columns)
        && image.column < columns.end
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

/// A complete `ESC [ ... final` sequence at the start of `input`: whether it
/// is a private (`ESC [ ?`) one, its numeric parameters, final byte and
/// length. `None` asks for more input.
fn csi(input: &[u8]) -> Option<(bool, Vec<Option<u16>>, u8, usize)> {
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
    let (private, body) = match body.strip_prefix('?') {
        Some(body) => (true, body),
        None => (false, body),
    };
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
    Some((private, parameters, input[end], end + 1))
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
    use crate::terminal_caps::ImageProtocol;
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

    /// Rows above the rewind window are in scrollback, which the cursor
    /// cannot reach. As upstream does, a change there clears the screen and
    /// scrollback and prints the whole document, shell rows included.
    #[test]
    fn a_change_above_the_rewind_window_reprints_the_whole_document() {
        let mut replay = Replay::below_prompt(30, 6, 2);
        let mut document = numbered(20, "line");
        replay.draw(document.clone());
        document[2] = Line::raw("line 002 edited");
        document.push(Line::raw("appended"));
        assert_eq!(replay.draw(document.clone()), InlinePlan::Full);
        replay.assert_shows(&document);
        assert_eq!(replay.screen.text()[2], "line 002 edited");
        assert_eq!(replay.rows_on_screen(), 5);
        // The same change made at the same length.
        document[3] = Line::raw("line 003 edited");
        assert_eq!(replay.draw(document.clone()), InlinePlan::Full);
        replay.assert_shows(&document);
        // Changes inside the window are still drawn where they stand.
        document[19] = Line::raw("line 019 edited");
        assert_eq!(replay.draw(document.clone()), InlinePlan::InPlace(vec![19]));
        replay.assert_shows(&document);
        // A document shorter than the screen starts at its top.
        let mut replay = Replay::below_prompt(30, 12, 3);
        let mut document = numbered(20, "line");
        replay.draw(document.clone());
        document.truncate(4);
        document[0] = Line::raw("line 000 edited");
        assert_eq!(replay.draw(document.clone()), InlinePlan::Full);
        replay.assert_shows(&document);
        assert_eq!(replay.screen.row, 4);
    }

    /// The bytes of a full render, in the upstream order.
    #[test]
    fn a_full_render_is_one_synchronized_update_in_the_upstream_order() {
        let mut inline = Inline::default();
        let mut document = numbered(10, "line");
        inline
            .draw(&mut Vec::new(), 30, 4, document.clone())
            .unwrap();
        document[0] = Line::raw("first");
        let mut output = Vec::new();
        assert_eq!(
            inline.draw(&mut output, 30, 4, document).unwrap(),
            InlinePlan::Full
        );
        let output = String::from_utf8(output).unwrap();
        assert!(
            output.starts_with("\x1b[?2026h\x1b[2J\x1b[1;1H\x1b[3J"),
            "{output:?}"
        );
        assert!(output.ends_with("\r\n\x1b[?2026l"), "{output:?}");
        assert_eq!(output.matches("\r\n").count(), 10);
        assert_eq!(inline.on_screen(), 3);
    }

    /// Every update that writes is one synchronized update, as the upstream
    /// main-screen renderer writes each one; an unchanged document writes
    /// nothing.
    #[test]
    fn every_update_is_one_synchronized_update() {
        let mut inline = Inline::default();
        let mut update = |document: &[Line<'static>]| {
            let mut output = Vec::new();
            let plan = inline.draw(&mut output, 30, 10, document.to_vec()).unwrap();
            (plan, String::from_utf8(output).unwrap())
        };
        let mut document = numbered(5, "line");
        let mut steps = vec![update(&document)];
        document[3] = Line::raw("edited");
        steps.push(update(&document));
        document.push(Line::raw("appended"));
        steps.push(update(&document));
        document.remove(1);
        steps.push(update(&document));
        // A change above the window takes a full render.
        let mut long = numbered(30, "row");
        steps.push(update(&long));
        long[0] = Line::raw("first");
        steps.push(update(&long));
        // Clearing the document, as before a suspend.
        steps.push(update(&[]));
        let plans: Vec<&InlinePlan> = steps.iter().map(|(plan, _)| plan).collect();
        assert_eq!(
            plans,
            [
                &InlinePlan::From { rewind: 0, from: 0 },
                &InlinePlan::InPlace(vec![3]),
                &InlinePlan::From { rewind: 0, from: 5 },
                &InlinePlan::From { rewind: 5, from: 1 },
                &InlinePlan::From { rewind: 5, from: 0 },
                &InlinePlan::Full,
                &InlinePlan::From { rewind: 9, from: 0 },
            ]
        );
        for (plan, output) in &steps {
            assert!(output.starts_with("\x1b[?2026h"), "{plan:?}: {output:?}");
            assert!(output.ends_with("\x1b[?2026l"), "{plan:?}: {output:?}");
            assert_eq!(output.matches("\x1b[?2026h").count(), 1, "{output:?}");
            assert_eq!(output.matches("\x1b[?2026l").count(), 1, "{output:?}");
        }
        let (plan, output) = update(&[]);
        assert_eq!(plan, InlinePlan::Unchanged);
        assert_eq!(output, "");
    }

    /// After the document shrinks, the rows above the cursor are fewer than
    /// `height - 1`; the planner rewinds only over them, and a change above
    /// them takes a full render.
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
        // scrollback.
        let (mut replay, mut document) = shrunken();
        document[11] = Line::raw("line 011 edited");
        assert_eq!(replay.draw(document.clone()), InlinePlan::Full);
        replay.assert_shows(&document);
        assert_eq!(replay.rows_on_screen(), 7);
        // Later changes inside the window are drawn where they stand.
        document[11] = Line::raw("line 011 edited again");
        assert_eq!(replay.draw(document.clone()), InlinePlan::InPlace(vec![11]));
        replay.assert_shows(&document);

        // An insertion there is printed the same way.
        let (mut replay, mut document) = shrunken();
        document.insert(12, Line::raw("inserted"));
        assert_eq!(replay.draw(document.clone()), InlinePlan::Full);
        replay.assert_shows(&document);
    }

    /// A shrink whose new end is above the window would leave nothing of the
    /// document on screen; as upstream does, it takes a full render.
    #[test]
    fn a_shrink_past_the_window_reprints_the_whole_document() {
        let mut replay = Replay::new(30, 8);
        let mut document = numbered(40, "line");
        replay.draw(document.clone());
        document.truncate(20);
        assert_eq!(replay.draw(document.clone()), InlinePlan::Full);
        replay.assert_shows(&document);
        assert_eq!(replay.rows_on_screen(), 7);
        document[18] = Line::raw("line 018 edited");
        assert_eq!(replay.draw(document.clone()), InlinePlan::InPlace(vec![18]));
        replay.assert_shows(&document);
    }

    /// Clearing the document, as before suspending, rewinds over the rows on
    /// screen and leaves scrollback alone.
    #[test]
    fn clearing_the_document_only_rewinds() {
        let mut replay = Replay::below_prompt(30, 6, 1);
        replay.draw(numbered(20, "line"));
        assert_eq!(
            replay.draw(Vec::new()),
            InlinePlan::From { rewind: 5, from: 0 }
        );
        assert!(replay.screen.blank_from_cursor());
        assert_eq!(replay.screen.scrollback.len(), 16);
        // The next document prints below the cursor.
        let document = numbered(3, "again");
        assert_eq!(
            replay.draw(document.clone()),
            InlinePlan::From { rewind: 0, from: 0 }
        );
        assert_eq!(
            replay.screen.text()[16..],
            ["again 000", "again 001", "again 002"]
        );
    }

    /// The window is at most `height - 1` rows, so a lower terminal reaches
    /// fewer rows.
    #[test]
    fn the_window_never_exceeds_the_height() {
        for (height, reached) in [(6, true), (4, true), (3, false)] {
            let mut inline = Inline::default();
            let mut document = numbered(10, "line");
            inline
                .draw(&mut Vec::new(), 30, height, document.clone())
                .unwrap();
            document[7] = Line::raw("line 007 edited");
            let plan = inline.plan(30, height, &document);
            assert_eq!(plan == InlinePlan::InPlace(vec![7]), reached, "{plan:?}");
            assert_eq!(plan == InlinePlan::Full, !reached, "{plan:?}");
            document[7] = Line::raw("line 007");
            document.push(Line::raw("appended"));
            assert_eq!(
                inline.plan(30, height, &document),
                InlinePlan::From {
                    rewind: 0,
                    from: 10
                }
            );
        }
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
    /// random height, with an occasional resize. After every draw the
    /// terminal shows exactly the document, and the planner's count of rows
    /// on screen matches the terminal's.
    #[test]
    fn random_updates_keep_the_terminal_equal_to_the_document() {
        const WIDTH: u16 = 24;
        for seed in 1..=300_u64 {
            let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let mut height = 3 + random.below(8) as u16;
            let mut width = WIDTH;
            let prompt = random.below(usize::from(height) + 3);
            let mut replay = Replay::below_prompt(width, height, prompt);
            let mut document: Vec<Line<'static>> = Vec::new();
            let mut label = 0;
            for step in 0..40 {
                // The model fills a resized screen with stale rows, which
                // the full render after it clears.
                let size = (WIDTH - random.below(6) as u16, 3 + random.below(8) as u16);
                let resize =
                    !document.is_empty() && random.below(12) == 0 && size != (width, height);
                if resize {
                    (width, height) = size;
                    replay.resize(width, height);
                }
                let length = document.len();
                let window = replay.rows_on_screen();
                let low = if random.below(8) == 0 {
                    0
                } else {
                    length.saturating_sub(window)
                };
                let at = low + random.below(length - low + 1);
                let count = 1 + random.below(10);
                let row_width = usize::from(width);
                match random.below(5) {
                    0 => {
                        for _ in 0..count {
                            let row = fresh(&mut random, &mut label, row_width);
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
                                *row = fresh(&mut random, &mut label, row_width);
                            }
                        }
                    }
                    _ => {
                        if at < length {
                            document[at] = fresh(&mut random, &mut label, row_width);
                        }
                        for _ in 0..count {
                            let row = fresh(&mut random, &mut label, row_width);
                            document.push(row);
                        }
                    }
                }
                // The app's document always holds its dock; only clearing
                // it before a suspend draws none, which only rewinds.
                if document.is_empty() {
                    document.push(fresh(&mut random, &mut label, row_width));
                }
                let plan = replay.draw(document.clone());
                let context = format!(
                    "seed {seed}, step {step}, {width}x{height} below {prompt} rows, {plan:?}"
                );
                assert!(!resize || plan == InlinePlan::Full, "{context}");
                if let Err(problem) = replay.check(&document) {
                    panic!("{context}: {problem}");
                }
                if let Err(problem) = replay.check_screen(&document) {
                    panic!("{context}: {problem}");
                }
                assert_eq!(
                    replay.inline.on_screen,
                    replay.rows_on_screen(),
                    "{context}: rows on screen"
                );
            }
        }
    }

    /// As upstream does, a new width or height reprints the whole document; the
    /// terminal may have reflowed or dropped rows.
    #[test]
    fn a_new_terminal_size_reprints_the_whole_document() {
        let mut replay = Replay::below_prompt(40, 6, 2);
        let document = numbered(10, "line");
        replay.draw(document.clone());
        replay.resize(30, 6);
        assert_eq!(replay.draw(document.clone()), InlinePlan::Full);
        replay.assert_shows(&document);
        replay.resize(30, 9);
        assert_eq!(replay.draw(document.clone()), InlinePlan::Full);
        replay.assert_shows(&document);
        assert_eq!(replay.rows_on_screen(), 8);
        assert_eq!(replay.draw(document.clone()), InlinePlan::Unchanged);
    }

    fn image(id: u32, rows: u16) -> RowImage {
        RowImage {
            id,
            fit: crate::images::Fit { columns: 4, rows },
            image: std::sync::Arc::new(crate::images::Prepared {
                base64: "QUJD".into(),
                dimensions: quip_types::image::ImageDimensions {
                    width: 36,
                    height: 18 * u32::from(rows),
                },
            }),
            protocol: ImageProtocol::Kitty,
        }
    }

    /// `text` rows, then an image of `rows` rows, its first row and the blank rows kept for it,
    /// then `after` rows, with the image's row.
    fn with_image(
        before: usize,
        id: u32,
        rows: u16,
        after: usize,
    ) -> (Vec<Line<'static>>, Vec<Option<RowImage>>) {
        let mut lines = numbered(before, "line");
        let mut images = vec![None; before];
        images.push(Some(image(id, rows)));
        lines.extend((0..rows).map(|_| Line::default()));
        lines.extend(numbered(after, "after"));
        (lines, images)
    }

    /// Where the terminal should show each image of `images`.
    fn anchors(images: &[Option<RowImage>]) -> Vec<Image> {
        images
            .iter()
            .enumerate()
            .filter_map(|(row, image)| {
                let image = image.as_ref()?;
                Some(Image {
                    id: image.id,
                    row,
                    column: 0,
                    columns: image.fit.columns,
                    rows: image.fit.rows,
                })
            })
            .collect()
    }

    /// As the reference agent does, the rows kept for an image are written first, so the screen
    /// scrolls far enough, then the cursor goes back up to send the image and down again.
    #[test]
    fn an_image_is_sent_from_its_first_row_once_the_rows_kept_for_it_are_written() {
        let (lines, images) = with_image(1, 7, 4, 1);
        let mut output = Vec::new();
        super::super::write_lines(&mut output, 30, 10, &lines, &[], &images).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(
            output.contains(
                "\x1b[3A\x1b[1G\x1b_Ga=T,f=100,q=2,C=1,c=4,r=4,i=7;QUJD\x1b\\\x1b[3B\r\n"
            ),
            "{output:?}"
        );
        // At the bottom of a short screen too.
        for height in [5, 6, 10] {
            let mut replay = Replay::below_prompt(30, height, 2);
            replay.draw_images(lines.clone(), images.clone());
            replay.assert_shows(&lines);
            assert_eq!(replay.images(), anchors(&images), "height {height}");
        }
        // An image taller than the screen is sent from its first row and runs down over the
        // rows written after it.
        let mut replay = Replay::new(30, 4);
        replay.draw_images(lines.clone(), images.clone());
        replay.assert_shows(&lines);
        assert_eq!(replay.images(), anchors(&images));
    }

    #[test]
    fn rows_below_an_image_change_without_sending_it_again() {
        let mut replay = Replay::new(30, 12);
        let (mut lines, images) = with_image(2, 9, 3, 2);
        replay.draw_images(lines.clone(), images.clone());
        // The dock below changes in place, and rows added below print from the first change.
        lines[6] = Line::raw("after 001 edited");
        assert_eq!(
            replay.draw_images(lines.clone(), images.clone()),
            InlinePlan::InPlace(vec![6])
        );
        lines.push(Line::raw("streamed"));
        assert_eq!(
            replay.draw_images(lines.clone(), images.clone()),
            InlinePlan::From { rewind: 0, from: 7 }
        );
        replay.assert_shows(&lines);
        assert_eq!(replay.images(), anchors(&images));
    }

    #[test]
    fn a_change_among_an_image_rows_writes_it_again_from_its_first_row() {
        let mut replay = Replay::new(30, 12);
        let (lines, images) = with_image(2, 9, 4, 2);
        replay.draw_images(lines.clone(), images.clone());
        // The image is smaller now: its kept rows end earlier.
        let (smaller, resized) = with_image(2, 9, 2, 2);
        assert_eq!(
            replay.draw_images(smaller.clone(), resized.clone()),
            InlinePlan::From { rewind: 6, from: 2 }
        );
        replay.assert_shows(&smaller);
        assert_eq!(replay.images(), anchors(&resized));
        // A row written into its kept rows takes the image's first row with it.
        let mut written = smaller.clone();
        written[3] = Line::raw("over the image");
        assert_eq!(
            replay.draw_images(written.clone(), resized.clone()),
            InlinePlan::From { rewind: 4, from: 2 }
        );
        replay.assert_shows(&written);
        // The image's first row is a row of text again: the image is deleted.
        let mut gone = written.clone();
        gone[2] = Line::raw("fallback");
        assert_eq!(
            replay.draw_images(gone.clone(), Vec::new()),
            InlinePlan::From { rewind: 4, from: 2 }
        );
        replay.assert_shows(&gone);
        assert!(replay.images().is_empty());
    }

    /// A full render deletes the images it printed before and sends them again, as the reference
    /// agent does, and an image in scrollback keeps its row.
    #[test]
    fn a_full_render_sends_every_image_again() {
        let mut replay = Replay::below_prompt(30, 8, 2);
        let (mut lines, mut images) = with_image(3, 4, 3, 2);
        let (more, more_images) = with_image(0, 5, 2, 12);
        images.resize(lines.len(), None);
        images.extend(more_images);
        lines.extend(more);
        replay.draw_images(lines.clone(), images.clone());
        replay.assert_shows(&lines);
        assert_eq!(replay.images(), anchors(&images));
        lines[0] = Line::raw("line 000 edited");
        assert_eq!(
            replay.draw_images(lines.clone(), images.clone()),
            InlinePlan::Full
        );
        replay.assert_shows(&lines);
        assert_eq!(replay.images(), anchors(&images));
        replay.resize(30, 9);
        assert_eq!(
            replay.draw_images(lines.clone(), images.clone()),
            InlinePlan::Full
        );
        assert_eq!(replay.images(), anchors(&images));
    }

    /// An iTerm2 image of `rows` rows at 4 columns: a PNG as many 9 x 18 pixel cells tall.
    fn iterm2_image(id: u32, rows: u16) -> RowImage {
        let mut png = Vec::new();
        ::image::DynamicImage::ImageRgb8(::image::RgbImage::new(36, 18 * u32::from(rows)))
            .write_to(
                &mut std::io::Cursor::new(&mut png),
                ::image::ImageFormat::Png,
            )
            .unwrap();
        let prepared = crate::images::prepare("image/png", &png, ImageProtocol::Iterm2).unwrap();
        RowImage {
            id,
            fit: crate::images::Fit { columns: 4, rows },
            image: std::sync::Arc::new(prepared),
            protocol: ImageProtocol::Iterm2,
        }
    }

    /// [`with_image`] with an iTerm2 image.
    fn with_iterm2_image(
        before: usize,
        id: u32,
        rows: u16,
        after: usize,
    ) -> (Vec<Line<'static>>, Vec<Option<RowImage>>) {
        let (lines, mut images) = with_image(before, id, rows, after);
        images[before] = Some(iterm2_image(id, rows));
        (lines, images)
    }

    /// Where the terminal should draw each iTerm2 image of `images`.
    fn cell_anchors(images: &[Option<RowImage>]) -> Vec<Image> {
        anchors(images)
            .into_iter()
            .map(|image| Image { id: 0, ..image })
            .collect()
    }

    /// As the reference agent does, an iTerm2 image's rows are written first, then the cursor
    /// goes back up to their first row and the image is drawn down over them, which leaves the
    /// cursor on its last row: no kitty command is sent and the cursor is not moved down again.
    #[test]
    fn an_iterm2_image_is_drawn_up_from_its_last_row() {
        let (lines, images) = with_iterm2_image(1, 7, 4, 1);
        let mut output = Vec::new();
        super::super::write_lines(&mut output, 30, 10, &lines, &[], &images).unwrap();
        let output = String::from_utf8(output).unwrap();
        let image = images[1].as_ref().unwrap();
        let command = crate::images::iterm2::display(&image.image.base64, image.fit);
        assert!(
            output.contains(&format!("\x1b[3A{command}\r\n")),
            "{output:?}"
        );
        assert!(!output.contains("\x1b_G"), "{output:?}");
        assert_eq!(output.matches("\x1b]1337;File=inline=1;size=").count(), 1);
        for height in [5, 6, 10] {
            let mut replay = Replay::below_prompt(30, height, 2);
            replay.draw_images(lines.clone(), images.clone());
            replay.assert_shows(&lines);
            assert_eq!(
                replay.cell_images(),
                cell_anchors(&images),
                "height {height}"
            );
            assert!(replay.images().is_empty());
        }
        // An image taller than the screen is drawn from its first row and moves the cursor down
        // over its own rows, which are not written again.
        let mut replay = Replay::new(30, 4);
        replay.draw_images(lines.clone(), images.clone());
        replay.assert_shows(&lines);
        assert_eq!(replay.cell_images(), cell_anchors(&images));
        // A one-row image is drawn where its row is.
        let (lines, images) = with_iterm2_image(2, 3, 1, 2);
        let mut replay = Replay::new(30, 10);
        replay.draw_images(lines.clone(), images.clone());
        replay.assert_shows(&lines);
        assert_eq!(replay.cell_images(), cell_anchors(&images));
    }

    /// An iTerm2 image of `width` x `height` pixels, sized as the transcript sizes it at most
    /// `width_cells` wide in a 30-column chat whose cells the client takes to be `cell`.
    fn sized_iterm2_image(
        width: u32,
        height: u32,
        cell: crate::images::CellSize,
        width_cells: u16,
    ) -> RowImage {
        let mut png = Vec::new();
        ::image::DynamicImage::ImageRgb8(::image::RgbImage::new(width, height))
            .write_to(
                &mut std::io::Cursor::new(&mut png),
                ::image::ImageFormat::Png,
            )
            .unwrap();
        let prepared = crate::images::prepare("image/png", &png, ImageProtocol::Iterm2).unwrap();
        RowImage {
            id: 1,
            fit: crate::images::fit_in(
                30,
                width_cells,
                prepared.dimensions,
                cell,
                ImageProtocol::Iterm2,
            ),
            image: std::sync::Arc::new(prepared),
            protocol: ImageProtocol::Iterm2,
        }
    }

    /// iTerm2 counts an image's rows from its shape at its own cell size when it is not told
    /// them: an image whose height limits it has its columns rounded up, so it would take one row
    /// more than was kept for it even at the cell size the client knows, and a client that takes
    /// the cells to be narrower than iTerm2's would keep too few rows for any image. Each would
    /// leave the cursor below the row the writer counts on and send every later update to the
    /// wrong row. The command names the rows kept, so the image takes exactly them.
    #[test]
    fn an_iterm2_image_takes_the_rows_kept_for_it_whatever_its_shape_or_the_cell_size() {
        let narrow = crate::images::CellSize {
            width: 8,
            height: 18,
        };
        for (image, rows) in [
            // 4 columns at 8 x 18 keep 2 rows; iTerm2's 9 x 18 cells would need 3.
            (sized_iterm2_image(36, 180, narrow, 4), 2),
            // At most 5 rows, the image is 5 columns wide, which at 9 x 18 cells would need
            // 6 rows.
            (
                sized_iterm2_image(100, 210, crate::images::CellSize::default(), 10),
                5,
            ),
        ] {
            assert_eq!(image.fit.rows, rows);
            let command = crate::images::iterm2::display(&image.image.base64, image.fit);
            assert!(
                command.contains(&format!(";height={rows}:")),
                "{:?}",
                &command[..60]
            );
            let mut lines = numbered(2, "line");
            let mut images = vec![None; 2];
            images.push(Some(image));
            lines.extend((0..rows).map(|_| Line::default()));
            lines.extend(numbered(2, "after"));
            for height in [6, 12] {
                let mut replay = Replay::new(30, height);
                replay.draw_images(lines.clone(), images.clone());
                replay.assert_shows(&lines);
                assert_eq!(replay.cell_images(), cell_anchors(&images));
                let mut edited = lines.clone();
                edited[0] = Line::raw("line 000 edited");
                replay.draw_images(edited.clone(), images.clone());
                replay.assert_shows(&edited);
                let last = edited.len() - 1;
                edited[last] = Line::raw("after 001 edited");
                assert_eq!(
                    replay.draw_images(edited.clone(), images.clone()),
                    InlinePlan::InPlace(vec![last])
                );
                replay.assert_shows(&edited);
                assert_eq!(replay.cell_images(), cell_anchors(&images));
            }
        }
    }

    /// An update that writes over an iTerm2 image's rows clears them with the screen, so it
    /// draws the image again from its first row; nothing is deleted, as kitty images are.
    #[test]
    fn an_update_over_an_iterm2_image_draws_it_again() {
        let mut replay = Replay::new(30, 12);
        let (mut lines, images) = with_iterm2_image(2, 9, 3, 2);
        replay.draw_images(lines.clone(), images.clone());
        assert_eq!(replay.cell_images(), cell_anchors(&images));
        // Rows below change without touching it.
        lines[6] = Line::raw("after 001 edited");
        assert_eq!(
            replay.draw_images(lines.clone(), images.clone()),
            InlinePlan::InPlace(vec![6])
        );
        replay.assert_shows(&lines);
        assert_eq!(replay.cell_images(), cell_anchors(&images));
        // A row written into its rows takes the image's first row with it, and the image is
        // not drawn, since it would cover that row.
        let mut written = lines.clone();
        written[3] = Line::raw("over the image");
        let mut output = Vec::new();
        let mut inline = std::mem::take(&mut replay.inline);
        let plan = inline
            .draw_linked(
                &mut output,
                30,
                12,
                written.clone(),
                Vec::new(),
                images.clone(),
            )
            .unwrap();
        replay.inline = inline;
        replay.screen.feed(&output);
        assert_eq!(plan, InlinePlan::From { rewind: 5, from: 2 });
        let output = String::from_utf8(output).unwrap();
        assert!(!output.contains("\x1b_G"), "{output:?}");
        assert!(!output.contains("\x1b]1337"), "{output:?}");
        replay.assert_shows(&written);
        assert!(replay.cell_images().is_empty());
        // Its rows kept again, it is drawn again.
        assert_eq!(
            replay.draw_images(lines.clone(), images.clone()),
            InlinePlan::From { rewind: 5, from: 2 }
        );
        replay.assert_shows(&lines);
        assert_eq!(replay.cell_images(), cell_anchors(&images));
        // The image's first row is a row of text again: nothing draws it.
        let mut gone = lines.clone();
        gone[2] = Line::raw("fallback");
        replay.draw_images(gone.clone(), Vec::new());
        replay.assert_shows(&gone);
        assert!(replay.cell_images().is_empty());
        // A full render draws the image again.
        let mut replay = Replay::below_prompt(30, 8, 2);
        let (mut lines, images) = with_iterm2_image(3, 4, 3, 12);
        replay.draw_images(lines.clone(), images.clone());
        lines[0] = Line::raw("line 000 edited");
        assert_eq!(
            replay.draw_images(lines.clone(), images.clone()),
            InlinePlan::Full
        );
        replay.assert_shows(&lines);
        assert_eq!(replay.cell_images(), cell_anchors(&images));
    }
}
