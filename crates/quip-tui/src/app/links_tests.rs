//! Links in the chat: drawn as OSC 8 links where the terminal shows them, and as their text with
//! the target after it where it does not.

use super::tests::{attached, screen, wheel};
use super::*;
use crate::{
    network::Update,
    terminal::Inline,
    terminal_caps::{Detector, Environment},
};
use crossterm::event::{MouseButton, MouseEventKind};
use quip_types::{ContentBlock, ConversationNode, Message, NodeId, NodePayload, Role};
use ratatui::{
    Terminal,
    backend::{CrosstermBackend, TestBackend},
    buffer::CellDiffOption,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::mpsc;

const REPLY: &str = "Read [the docs](https://e.example/docs) now.";
const TARGET: &str = "https://e.example/docs";

fn reply(app: &App, text: &str) -> ConversationNode {
    let branch = app.branch.as_ref().unwrap();
    ConversationNode {
        step_ms: None,
        id: NodeId::new(),
        parent: None,
        session_id: branch.session_id,
        branch_id: branch.id,
        created_at: 1,
        payload: NodePayload::Message(Message::text(Role::Assistant, text)),
    }
}

fn show(app: &mut App, text: &str) {
    let branch = app.branch.clone().unwrap();
    let nodes = vec![reply(app, text)];
    app.update(Update::History {
        branch,
        nodes,
        older: false,
        summaries: Vec::new(),
        names: Default::default(),
    });
}

fn chat(hyperlinks: bool, fullscreen: bool) -> App {
    let mut app = attached();
    app.fullscreen = fullscreen;
    app.capabilities.hyperlinks = hyperlinks;
    show(&mut app, REPLY);
    app
}

fn drawn(app: &mut App) -> Terminal<TestBackend> {
    let mut terminal = Terminal::new(TestBackend::new(60, 16)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    terminal
}

/// The text of each run of cells of `row` that links to `target`, without its style escapes,
/// with the width the run's cell is forced to.
fn linked_runs(terminal: &Terminal<TestBackend>, row: u16, target: &str) -> Vec<(String, u16)> {
    let buffer = terminal.backend().buffer();
    let open = format!("\x1b]8;;{target}\x1b\\");
    (0..buffer.area.width)
        .filter_map(|x| {
            let cell = &buffer[(x, row)];
            let text = cell
                .symbol()
                .strip_prefix(&open)?
                .split("\x1b]8;;\x1b\\")
                .next()?;
            let CellDiffOption::ForcedWidth(width) = cell.diff_option else {
                panic!("a link's run keeps its width: {cell:?}");
            };
            let mut plain = String::new();
            let mut rest = text;
            while let Some(escape) = rest.find('\x1b') {
                plain.push_str(&rest[..escape]);
                let after = &rest[escape..];
                rest = &after[after.find('m').map_or(after.len(), |end| end + 1)..];
            }
            plain.push_str(rest);
            Some((plain, width.get()))
        })
        .collect()
}

#[test]
fn fullscreen_draws_a_link_on_a_row_inside_one_osc_8_pair() {
    let mut app = chat(true, true);
    let terminal = drawn(&mut app);
    let rows = screen(&terminal);
    let row = rows.iter().position(|row| row.contains("Read ")).unwrap();
    assert_eq!(
        linked_runs(&terminal, row as u16, TARGET),
        [("the docs".to_owned(), 8)]
    );
    assert_eq!(rows.concat().matches("\x1b]8;;https").count(), 1);
    assert!(!rows.concat().contains("(https://"));
}

#[test]
fn without_links_the_target_follows_the_text_and_no_escape_is_drawn() {
    let mut app = chat(false, true);
    let terminal = drawn(&mut app);
    let rows = screen(&terminal);
    assert!(
        rows.iter()
            .any(|row| row.contains("Read the docs (https://e.example/docs) now.")),
        "{rows:#?}"
    );
    assert!(!rows.concat().contains('\x1b'));

    // Regular mode writes no OSC 8 either.
    let mut app = chat(false, false);
    let lines = app.inline_document(60, 16);
    assert!(app.composed_links().is_empty());
    let mut output = Vec::new();
    Inline::default()
        .draw_linked(&mut output, 60, 16, lines, app.composed_links(), Vec::new())
        .unwrap();
    assert!(!String::from_utf8(output).unwrap().contains("\x1b]8"));
}

#[test]
fn regular_mode_writes_links_on_the_rows_that_hold_them() {
    let mut app = chat(true, false);
    let lines = app.inline_document(60, 16);
    let links = app.composed_links();
    let row = lines
        .iter()
        .position(|line| line.to_string().contains("Read "))
        .unwrap();
    let spans = links[row].as_deref().unwrap();
    assert_eq!(spans.len(), 1);
    let text = lines[row].to_string();
    let start = text.find("the docs").unwrap();
    assert_eq!(
        (usize::from(spans[0].start), usize::from(spans[0].end)),
        (start, start + "the docs".len())
    );
    assert_eq!(&*spans[0].target, TARGET);
    assert!(
        links
            .iter()
            .enumerate()
            .all(|(index, links)| index == row || links.is_none())
    );

    let mut output = Vec::new();
    let mut inline = Inline::default();
    inline
        .draw_linked(
            &mut output,
            60,
            16,
            lines.clone(),
            links.clone(),
            Vec::new(),
        )
        .unwrap();
    let output = String::from_utf8(output).unwrap();
    let open = output.find(&format!("\x1b]8;;{TARGET}\x1b\\")).unwrap();
    let close = output[open..].find("\x1b]8;;\x1b\\").unwrap() + open;
    assert!(output[open..close].contains("the") && output[open..close].contains("docs"));
    assert!(!output[open..close].contains("now"));
    // The next frame plans the same rows as unchanged.
    let next = app.inline_document(60, 16);
    assert_eq!(
        inline.plan_linked(60, 16, &next, &app.composed_links(), &[]),
        crate::terminal::InlinePlan::Unchanged
    );

    // On exit, the document keeps its links.
    let exit = app.exit_document(60, 16);
    let exit_links = app.composed_links();
    assert_eq!(exit[row].to_string(), lines[row].to_string());
    assert_eq!(exit_links[row], links[row]);
}

#[test]
fn turning_links_off_draws_the_chat_again_without_them() {
    let mut app = chat(true, true);
    drawn(&mut app);
    app.capabilities.hyperlinks = false;
    let terminal = drawn(&mut app);
    let rows = screen(&terminal);
    assert!(
        rows.iter()
            .any(|row| row.contains("the docs (https://e.example/docs)"))
    );
    assert!(!rows.concat().contains('\x1b'));
}

static TMUX_ASKED: AtomicUsize = AtomicUsize::new(0);

fn tmux_forwarding_links() -> Option<String> {
    TMUX_ASKED.fetch_add(1, Ordering::SeqCst);
    Some("256,RGB,hyperlinks\n".into())
}

#[test]
fn inside_tmux_links_ask_it_once_the_chat_shows_something() {
    let mut app = attached();
    app.fullscreen = true;
    app.detect_terminal(Detector::new(
        Environment::of(&[("TMUX", "/tmp/tmux"), ("COLORTERM", "truecolor")]),
        tmux_forwarding_links,
    ));
    drawn(&mut app);
    assert_eq!(TMUX_ASKED.load(Ordering::SeqCst), 0);
    show(&mut app, REPLY);
    let terminal = drawn(&mut app);
    drawn(&mut app);
    assert_eq!(TMUX_ASKED.load(Ordering::SeqCst), 1);
    let rows = screen(&terminal);
    let row = rows.iter().position(|row| row.contains("Read ")).unwrap();
    assert_eq!(
        linked_runs(&terminal, row as u16, TARGET),
        [("the docs".to_owned(), 8)]
    );
}

/// A fullscreen chat with one call on `src/lib.rs`, drawn where the terminal shows links.
fn file_call(name: &str) -> (App, Terminal<TestBackend>) {
    let mut app = attached();
    app.fullscreen = true;
    app.capabilities.hyperlinks = true;
    let mut call = Message::text(Role::Assistant, "");
    call.content = vec![ContentBlock::tool_call(
        "r1",
        name,
        serde_json::json!({"path": "src/lib.rs"}),
    )];
    let mut result = Message::text(Role::Tool, "pub fn lib() {}");
    result.tool_call_id = Some("r1".into());
    let mut nodes = vec![reply(&app, ""), reply(&app, "")];
    nodes[0].payload = NodePayload::Message(call);
    nodes[1].payload = NodePayload::Message(result);
    let branch = app.branch.clone().unwrap();
    app.update(Update::History {
        branch,
        nodes,
        older: false,
        summaries: Vec::new(),
        names: Default::default(),
    });
    let terminal = drawn(&mut app);
    (app, terminal)
}

const LIB: &str = "file:///project%20with%20spaces/src/lib.rs";

#[test]
fn a_file_tool_links_its_path_from_the_chat_directory() {
    let (_app, terminal) = file_call("read");
    let rows = screen(&terminal);
    let row = rows
        .iter()
        .position(|row| row.contains("Read "))
        .unwrap_or_else(|| panic!("{rows:#?}"));
    assert_eq!(
        linked_runs(&terminal, row as u16, LIB),
        [("src/lib.rs".to_owned(), 10)]
    );
}

/// The screen row that shows `text` and the column of the first cell that links to `target`.
fn link_cell(terminal: &Terminal<TestBackend>, text: &str, target: &str) -> (u16, u16) {
    let rows = screen(terminal);
    let row = rows
        .iter()
        .position(|row| row.contains(text))
        .unwrap_or_else(|| panic!("{rows:#?}")) as u16;
    let buffer = terminal.backend().buffer();
    let open = format!("\x1b]8;;{target}\x1b\\");
    let column = (0..buffer.area.width)
        .find(|&x| buffer[(x, row)].symbol().starts_with(&open))
        .unwrap();
    (column, row)
}

fn press(app: &mut App, actions: &mpsc::Sender<Action>, column: u16, row: u16) {
    app.event(
        wheel(MouseEventKind::Down(MouseButton::Left), column, row),
        actions,
    );
}

fn release(app: &mut App, actions: &mpsc::Sender<Action>, column: u16, row: u16) {
    app.event(
        wheel(MouseEventKind::Up(MouseButton::Left), column, row),
        actions,
    );
}

fn click(app: &mut App, actions: &mpsc::Sender<Action>, column: u16, row: u16) {
    press(app, actions, column, row);
    release(app, actions, column, row);
}

/// The targets the client asked the worker to open since the last call.
fn opened(actions: &mut mpsc::Receiver<Action>) -> Vec<String> {
    let mut targets = Vec::new();
    while let Ok(action) = actions.try_recv() {
        if let Action::OpenLink(target) = action {
            targets.push(target);
        }
    }
    targets
}

#[test]
fn cached_history_keeps_link_selection_and_search_overlays_out_of_the_next_frame() {
    let mut app = chat(true, true);
    let (tx, _rx) = mpsc::channel(8);
    let mut terminal = drawn(&mut app);
    let (column, row) = link_cell(&terminal, "Read ", TARGET);
    let mut draw = |app: &mut App| {
        terminal
            .draw(|frame| app.draw(frame))
            .unwrap()
            .buffer
            .clone()
    };
    let clean = draw(&mut app);
    assert_eq!(draw(&mut app), clean);
    press(&mut app, &tx, column + 1, row);
    app.event(
        wheel(MouseEventKind::Drag(MouseButton::Left), column + 6, row),
        &tx,
    );
    assert!(app.selection.bounds().is_some());
    let selected = draw(&mut app);
    assert_ne!(selected, clean);
    app.history_cells = Default::default();
    assert_eq!(draw(&mut app), selected);
    assert_eq!(draw(&mut app), selected);
    app.reset_selection();
    assert_eq!(draw(&mut app), clean);

    app.key(
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('f'),
            crossterm::event::KeyModifiers::CONTROL.union(crossterm::event::KeyModifiers::SHIFT),
        ),
        &tx,
    );
    assert!(app.search.is_some());
    let searched = draw(&mut app);
    assert_ne!(searched, clean);
    app.history_cells = Default::default();
    assert_eq!(draw(&mut app), searched);
    assert_eq!(draw(&mut app), searched);
    app.search = None;
    assert_eq!(draw(&mut app), clean);
}

#[test]
fn hand_pointer_tracks_clickable_cells_without_opening_or_selecting() {
    let mut app = chat(true, true);
    let (tx, mut rx) = mpsc::channel(16);
    let mut terminal = drawn(&mut app);
    let (column, row) = link_cell(&terminal, "Read ", TARGET);
    for (x, hand) in [
        (column - 1, false),
        (column, true),
        (column + 7, true),
        (column + 8, false),
    ] {
        assert_eq!(
            app.event(wheel(MouseEventKind::Moved, x, row), &tx),
            (false, false)
        );
        assert_eq!(app.hand_pointer(), hand);
    }
    let hover = wheel(MouseEventKind::Moved, column, row);
    app.event(hover.clone(), &tx);
    app.event(Event::FocusLost, &tx);
    assert!(!app.hand_pointer());
    app.event(Event::FocusGained, &tx);
    assert!(!app.hand_pointer());
    app.event(hover.clone(), &tx);
    assert!(app.hand_pointer());
    app.event(
        wheel(MouseEventKind::Drag(MouseButton::Left), column, row),
        &tx,
    );
    assert!(!app.hand_pointer());
    app.event(hover.clone(), &tx);
    app.event(Event::Resize(60, 16), &tx);
    assert!(!app.hand_pointer());
    app.event(hover, &tx);
    assert!(app.hand_pointer());
    // Repaint under a stationary pointer.
    show(&mut app, "Plain text.");
    terminal.draw(|frame| app.draw(frame)).unwrap();
    assert!(!app.hand_pointer());
    assert!(opened(&mut rx).is_empty());
    assert!(app.selection.bounds().is_none());
}

#[test]
fn a_click_on_a_link_opens_its_target() {
    let mut app = chat(true, true);
    let (tx, mut rx) = mpsc::channel(16);
    let mut terminal = drawn(&mut app);
    let (column, row) = link_cell(&terminal, "Read ", TARGET);
    // A click on the link's last cell opens it, and leaves no selection.
    click(&mut app, &tx, column + 7, row);
    assert_eq!(opened(&mut rx), [TARGET]);
    assert_eq!(app.selection.bounds(), None);
    // The second click of a double click selects a word and opens nothing.
    click(&mut app, &tx, column + 7, row);
    assert_eq!(opened(&mut rx), Vec::<String>::new());
    assert!(app.selection.bounds().is_some());
    terminal.draw(|frame| app.draw(frame)).unwrap();

    // A drag from the link selects, and opens nothing.
    app.selection.reset();
    press(&mut app, &tx, column, row);
    app.event(
        wheel(MouseEventKind::Drag(MouseButton::Left), column + 3, row),
        &tx,
    );
    release(&mut app, &tx, column + 3, row);
    assert_eq!(opened(&mut rx), Vec::<String>::new());
    assert!(app.selection.bounds().is_some());

    // A click beside the link opens nothing, nor a press on it that ends elsewhere.
    app.selection.reset();
    click(&mut app, &tx, column - 2, row);
    press(&mut app, &tx, column, row);
    release(&mut app, &tx, column - 2, row);
    assert_eq!(opened(&mut rx), Vec::<String>::new());

    // Where the terminal shows no links, a click opens nothing.
    let mut app = chat(false, true);
    let terminal = drawn(&mut app);
    let rows = screen(&terminal);
    let row = rows.iter().position(|row| row.contains("Read ")).unwrap() as u16;
    let column = rows[usize::from(row)].find("the docs").unwrap() as u16;
    click(&mut app, &tx, column, row);
    assert_eq!(opened(&mut rx), Vec::<String>::new());
}

#[test]
fn a_link_opens_before_the_row_it_is_on_toggles() {
    let (mut app, mut terminal) = file_call("read");
    let (tx, mut rx) = mpsc::channel(16);
    let (column, row) = link_cell(&terminal, "Read ", LIB);
    app.event(wheel(MouseEventKind::Moved, 2, row), &tx);
    assert!(app.hand_pointer());
    let expanded = |app: &mut App, terminal: &mut Terminal<TestBackend>| {
        terminal.draw(|frame| app.draw(frame)).unwrap();
        // The row's box has the tool's name for a title.
        screen(terminal).iter().any(|row| row.starts_with(" read "))
    };
    click(&mut app, &tx, column, row);
    assert_eq!(opened(&mut rx), [LIB]);
    assert!(!expanded(&mut app, &mut terminal));
    // The row's other words still open its box.
    click(&mut app, &tx, 2, row);
    assert_eq!(opened(&mut rx), Vec::<String>::new());
    assert!(expanded(&mut app, &mut terminal));
}

#[test]
fn clicking_a_file_change_toggles_its_marker_but_opens_its_filename() {
    for (name, folded, open) in [
        ("edit", "[+] Edited ", "[-] edit "),
        ("write", "[+] Wrote ", "[-] write "),
    ] {
        let (mut app, mut terminal) = file_call(name);
        let (tx, mut rx) = mpsc::channel(16);
        for label in [folded, open] {
            let (column, row) = link_cell(&terminal, label, LIB);
            app.selection.reset();
            click(&mut app, &tx, column, row);
            assert_eq!(opened(&mut rx), [LIB]);
            terminal.draw(|frame| app.draw(frame)).unwrap();
            assert_eq!(link_cell(&terminal, label, LIB), (column, row));
            app.selection.reset();
            click(&mut app, &tx, 2, row);
            assert!(opened(&mut rx).is_empty());
            terminal.draw(|frame| app.draw(frame)).unwrap();
        }
        assert!(screen(&terminal).iter().any(|row| row.contains(folded)));
    }
}

#[test]
fn a_link_that_does_not_open_flashes_why() {
    let mut app = chat(true, true);
    app.update(Update::LinkFailed("xdg-open was not found".into()));
    let terminal = drawn(&mut app);
    assert!(
        screen(&terminal)
            .iter()
            .any(|row| row.contains("Open failed · xdg-open was not found"))
    );
    // So does one the worker could not take.
    let mut app = chat(true, true);
    let terminal = drawn(&mut app);
    let (column, row) = link_cell(&terminal, "Read ", TARGET);
    let (tx, _rx) = mpsc::channel(1);
    tx.try_send(Action::Picker).unwrap();
    click(&mut app, &tx, column, row);
    let terminal = drawn(&mut app);
    assert!(
        screen(&terminal)
            .iter()
            .any(|row| row.contains("Open failed · the worker's queue is full"))
    );
}

/// A terminal that plays the bytes ratatui writes: each cell's text and the link it was written
/// under. It follows cursor moves, OSC 8 and printed text, and skips other escapes.
#[derive(Clone)]
struct Played {
    width: u16,
    cells: Vec<(String, Option<String>)>,
    x: u16,
    y: u16,
    link: Option<String>,
}

impl Played {
    fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            cells: vec![(" ".to_owned(), None); usize::from(width) * usize::from(height)],
            x: 0,
            y: 0,
            link: None,
        }
    }

    fn play(&mut self, bytes: &str) {
        use unicode_segmentation::UnicodeSegmentation;
        use unicode_width::UnicodeWidthStr;
        let mut rest = bytes;
        while !rest.is_empty() {
            if let Some(csi) = rest.strip_prefix("\x1b[") {
                let end = csi.find(|ch: char| ('@'..='~').contains(&ch)).unwrap();
                if csi[end..].starts_with('H') {
                    let (row, column) = csi[..end].split_once(';').unwrap_or(("1", "1"));
                    self.y = row.parse::<u16>().unwrap() - 1;
                    self.x = column.parse::<u16>().unwrap() - 1;
                }
                rest = &csi[end + 1..];
            } else if let Some(osc) = rest.strip_prefix("\x1b]") {
                let end = osc.find("\x1b\\").unwrap();
                if let Some(target) = osc[..end].strip_prefix("8;;") {
                    self.link = (!target.is_empty()).then(|| target.to_owned());
                }
                rest = &osc[end + 2..];
            } else {
                let grapheme = rest.graphemes(true).next().unwrap();
                let width = grapheme.width() as u16;
                for column in 0..width.max(1) {
                    let x = self.x + column;
                    if x < self.width {
                        let text = if column == 0 { grapheme } else { "" };
                        self.cells
                            [usize::from(self.y) * usize::from(self.width) + usize::from(x)] =
                            (text.to_owned(), self.link.clone());
                    }
                }
                self.x += width;
                rest = &rest[grapheme.len()..];
            }
        }
    }

    fn row(&self, y: u16) -> &[(String, Option<String>)] {
        let start = usize::from(y) * usize::from(self.width);
        &self.cells[start..start + usize::from(self.width)]
    }
}

/// Bytes written to memory that the test reads back.
#[derive(Clone, Default)]
struct Written(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

impl std::io::Write for Written {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A fullscreen terminal whose frames are written to memory and played on a [`Played`] screen.
struct PlayedTerminal {
    terminal: Terminal<CrosstermBackend<Written>>,
    written: Written,
    screen: Played,
    /// What the last frame wrote.
    last: String,
}

impl PlayedTerminal {
    fn new(width: u16, height: u16) -> Self {
        let written = Written::default();
        let terminal = Terminal::with_options(
            CrosstermBackend::new(written.clone()),
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, width, height)),
            },
        )
        .unwrap();
        Self {
            terminal,
            written,
            screen: Played::new(width, height),
            last: String::new(),
        }
    }

    /// Draw a frame of `app` and play what it wrote.
    fn draw(&mut self, app: &mut App) -> &Played {
        self.terminal.draw(|frame| app.draw(frame)).unwrap();
        let bytes = std::mem::take(&mut *self.written.0.borrow_mut());
        self.last = String::from_utf8(bytes).unwrap();
        self.screen.play(&self.last);
        &self.screen
    }
}

const WIDE: &str = "https://wide.example";

/// A fullscreen chat whose reply is one long link of `text` repeated, drawn where the terminal
/// shows links on a 61 by 16 terminal whose frames are played.
fn long_link(text: &str) -> (App, PlayedTerminal) {
    let mut app = attached();
    app.fullscreen = true;
    app.capabilities.hyperlinks = true;
    show(&mut app, &format!("[{}]({WIDE})", text.repeat(600)));
    let mut terminal = PlayedTerminal::new(61, 16);
    terminal.draw(&mut app);
    (app, terminal)
}

/// The text and link of each cell of `row` from column `from` on.
fn cells_from(screen: &Played, row: u16, from: u16) -> Vec<(String, Option<String>)> {
    screen.row(row)[usize::from(from)..].to_vec()
}

/// What an overlay shows on rows `rows` from column `from`, drawn over the same chat on a test
/// backend where the terminal shows no links.
fn overlay_text(app: &mut App, rows: std::ops::Range<u16>, from: u16) -> Vec<String> {
    app.capabilities.hyperlinks = false;
    let mut terminal = Terminal::new(TestBackend::new(61, 16)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    app.capabilities.hyperlinks = true;
    let rows: Vec<String> = screen(&terminal)[usize::from(rows.start)..usize::from(rows.end)]
        .iter()
        .map(|row| row.chars().skip(usize::from(from)).collect())
        .collect();
    rows
}

/// The played text of `row` from column `from`, a wide character's second column left out.
fn text_from(screen: &Played, row: u16, from: u16) -> String {
    cells_from(screen, row, from)
        .iter()
        .map(|(text, _)| text.as_str())
        .collect()
}

#[test]
fn overlays_over_links_reach_the_terminal_whole() {
    // The link's wide characters start on odd columns, so each overlay below, whose left edge is
    // on an even column, cuts one.
    let (mut app, mut terminal) = long_link("界");
    let before = terminal.screen.row(0).to_vec();
    assert_eq!(before[53], ("界".to_owned(), Some(WIDE.to_owned())));
    assert!(
        before[1..59]
            .iter()
            .all(|(_, link)| link.as_deref() == Some(WIDE))
    );

    // The flash's cells are written whole and link nowhere, the character its left edge cuts
    // is blank, and the rest of the row keeps its link.
    app.screen_flash("Flash", Duration::from_secs(60));
    let screen = terminal.draw(&mut app);
    assert_eq!(text_from(screen, 0, 53), "  Flash ");
    assert!(
        cells_from(screen, 0, 53)
            .iter()
            .all(|(_, link)| link.is_none())
    );
    assert_eq!(screen.row(0)[..53], before[..53]);
    app.hover_cell = Some((53, 0));
    assert!(!app.hand_pointer());
    app.hover_cell = Some((51, 0));
    assert!(app.hand_pointer());
    // Without the flash, the link is written again where it was.
    app.flashes.clear();
    assert_eq!(terminal.draw(&mut app).row(0), before.as_slice());

    // The jump button likewise.
    let (tx, _rx) = mpsc::channel(4);
    app.key(
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::PageUp,
            crossterm::event::KeyModifiers::NONE,
        ),
        &tx,
    );
    let screen = terminal.draw(&mut app);
    let (row, columns) = app.view.jump_button.clone().unwrap();
    assert_eq!(columns.start, 12);
    let label = " ↓ Jump to latest message · Ctrl+End ";
    let text = text_from(screen, row, 11);
    assert!(text.starts_with(&format!(" {label}界")), "{text:?}");
    assert!(
        cells_from(screen, row, 11)[..label.chars().count() + 1]
            .iter()
            .all(|(_, link)| link.is_none())
    );
    assert_eq!(screen.row(row)[49].1.as_deref(), Some(WIDE));
    assert!(screen.row(row)[1..11].iter().all(|(text, link)| {
        link.as_deref() == Some(WIDE) && matches!(text.as_str(), "界" | "")
    }));

    // And the search panel, over three rows.
    app.key(
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('f'),
            crossterm::event::KeyModifiers::CONTROL.union(crossterm::event::KeyModifiers::SHIFT),
        ),
        &tx,
    );
    let shown = terminal.draw(&mut app).clone();
    for (column, visible) in [(25, true), (27, false), (30, false)] {
        app.event(wheel(MouseEventKind::Moved, column, 1), &tx);
        assert_eq!(app.hand_pointer(), visible);
    }
    let (click_tx, mut clicks) = mpsc::channel(4);
    click(&mut app, &click_tx, 30, 1);
    assert!(opened(&mut clicks).is_empty());
    click(&mut app, &click_tx, 25, 1);
    assert_eq!(opened(&mut clicks), [WIDE]);
    let panel = overlay_text(&mut app, 1..4, 28);
    for (row, panel) in (1..4).zip(panel) {
        assert_eq!(text_from(&shown, row, 27), format!(" {panel}"), "row {row}");
        assert!(
            cells_from(&shown, row, 27)
                .iter()
                .all(|(_, link)| link.is_none())
        );
        assert!(shown.row(row)[1..27].iter().all(|(text, link)| {
            link.as_deref() == Some(WIDE) && matches!(text.as_str(), "界" | "")
        }));
    }
}

#[test]
fn a_narrow_character_beside_an_overlay_keeps_its_text_and_link() {
    let (mut app, mut terminal) = long_link("aaa");
    let before = terminal.screen.clone();
    let linked = |cells: &[(String, Option<String>)]| {
        cells
            .iter()
            .all(|(text, link)| text == "a" && link.as_deref() == Some(WIDE))
    };
    app.screen_flash("Flash", Duration::from_secs(60));
    let screen = terminal.draw(&mut app);
    assert_eq!(text_from(screen, 0, 53), "a Flash ");
    assert_eq!(screen.row(0)[..54], before.row(0)[..54]);
    assert!(linked(&screen.row(0)[1..54]));
    assert!(
        cells_from(screen, 0, 54)
            .iter()
            .all(|(_, link)| link.is_none())
    );
    app.flashes.clear();

    let (tx, _rx) = mpsc::channel(4);
    app.key(
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::PageUp,
            crossterm::event::KeyModifiers::NONE,
        ),
        &tx,
    );
    let screen = terminal.draw(&mut app);
    let (row, columns) = app.view.jump_button.clone().unwrap();
    assert_eq!(columns.start, 12);
    assert!(text_from(screen, row, 11).starts_with("a ↓ Jump"));
    assert!(linked(&screen.row(row)[1..12]));
    assert!(screen.row(row)[12].1.is_none());

    app.key(
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('f'),
            crossterm::event::KeyModifiers::CONTROL.union(crossterm::event::KeyModifiers::SHIFT),
        ),
        &tx,
    );
    let screen = terminal.draw(&mut app);
    for row in 1..4 {
        assert!(linked(&screen.row(row)[1..28]), "row {row}");
        assert!(screen.row(row)[28].1.is_none());
    }
}

#[test]
fn a_long_link_writes_its_target_once_per_row() {
    // An 8,018-byte bare URL, wrapped over 41 rows of a 200-column terminal.
    let target = format!("https://x.example/{}", "a".repeat(8000));
    let mut app = attached();
    app.fullscreen = true;
    app.capabilities.hyperlinks = true;
    show(&mut app, &target);
    let mut terminal = PlayedTerminal::new(200, 50);
    let screen = terminal.draw(&mut app).clone();
    let rows: Vec<u16> = (0..50)
        .filter(|&row| {
            screen
                .row(row)
                .iter()
                .any(|(_, link)| link.as_deref() == Some(target.as_str()))
        })
        .collect();
    assert_eq!(rows.len(), 41);
    // Every character of the URL is on screen under its link.
    let shown: String = rows
        .iter()
        .flat_map(|&row| screen.row(row))
        .filter(|(_, link)| link.is_some())
        .map(|(text, _)| text.as_str())
        .collect();
    assert_eq!(shown, target);
    // The frame writes the target once per row, not once per cell.
    assert_eq!(terminal.last.matches(target.as_str()).count(), 41);
    assert!(terminal.last.len() < 41 * (target.len() + 512) + 64 * 1024);
    // A frame that changes nothing writes no link again.
    terminal.draw(&mut app);
    assert!(!terminal.last.contains("\x1b]8"));
}
