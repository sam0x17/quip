//! Links in the chat: drawn as OSC 8 links where the terminal shows them, and as their text with
//! the target after it where it does not.

use super::tests::{attached, screen};
use super::*;
use crate::{
    network::Update,
    terminal::Inline,
    terminal_caps::{Detector, Environment},
};
use quip_types::{ContentBlock, ConversationNode, Message, NodeId, NodePayload, Role};
use ratatui::{Terminal, backend::TestBackend, buffer::CellDiffOption};
use std::sync::atomic::{AtomicUsize, Ordering};

const REPLY: &str = "Read [the docs](https://e.example/docs) now.";
const TARGET: &str = "https://e.example/docs";

fn reply(app: &App, text: &str) -> ConversationNode {
    let branch = app.branch.as_ref().unwrap();
    ConversationNode {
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

/// The text of the cells of `row` that link to `target`, each with its forced width.
fn linked_cells(terminal: &Terminal<TestBackend>, row: u16, target: &str) -> Vec<(String, u16)> {
    let buffer = terminal.backend().buffer();
    let open = format!("\x1b]8;;{target}\x1b\\");
    (0..buffer.area.width)
        .filter_map(|x| {
            let cell = &buffer[(x, row)];
            let text = cell
                .symbol()
                .strip_prefix(&open)?
                .strip_suffix("\x1b]8;;\x1b\\")?;
            let CellDiffOption::ForcedWidth(width) = cell.diff_option else {
                panic!("a link cell keeps its width: {cell:?}");
            };
            Some((text.to_owned(), width.get()))
        })
        .collect()
}

#[test]
fn fullscreen_draws_each_cell_of_a_link_inside_osc_8() {
    let mut app = chat(true, true);
    let terminal = drawn(&mut app);
    let rows = screen(&terminal);
    let row = rows.iter().position(|row| row.contains("Read ")).unwrap();
    let cells = linked_cells(&terminal, row as u16, TARGET);
    let text: String = cells.iter().map(|(text, _)| text.as_str()).collect();
    assert_eq!(text, "the docs");
    assert!(cells.iter().all(|&(_, width)| width == 1));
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
        .draw_linked(&mut output, 60, 16, lines, app.composed_links())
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
        .draw_linked(&mut output, 60, 16, lines.clone(), links.clone())
        .unwrap();
    let output = String::from_utf8(output).unwrap();
    let open = output.find(&format!("\x1b]8;;{TARGET}\x1b\\")).unwrap();
    let close = output[open..].find("\x1b]8;;\x1b\\").unwrap() + open;
    assert!(output[open..close].contains("the") && output[open..close].contains("docs"));
    assert!(!output[open..close].contains("now"));
    // The next frame plans the same rows as unchanged.
    let next = app.inline_document(60, 16);
    assert_eq!(
        inline.plan_linked(60, 16, &next, &app.composed_links()),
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
    assert_eq!(linked_cells(&terminal, row as u16, TARGET).len(), 8);
}

#[test]
fn a_file_tool_links_its_path_from_the_chat_directory() {
    let mut app = attached();
    app.fullscreen = true;
    app.capabilities.hyperlinks = true;
    let mut call = Message::text(Role::Assistant, "");
    call.content = vec![ContentBlock::tool_call(
        "r1",
        "read",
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
    let rows = screen(&terminal);
    let row = rows
        .iter()
        .position(|row| row.contains("Read "))
        .unwrap_or_else(|| panic!("{rows:#?}"));
    let cells = linked_cells(
        &terminal,
        row as u16,
        "file:///project%20with%20spaces/src/lib.rs",
    );
    let text: String = cells.iter().map(|(text, _)| text.as_str()).collect();
    assert_eq!(text, "src/lib.rs");
}
