use super::super::tests::{attached, key, running};
use super::*;
use crate::{
    network::{Action, PickerRow, Update},
    palette::role,
};
use crossterm::event::{Event, KeyCode, KeyModifiers};
use quip_runtime::RuntimePaths;
use quip_types::*;
use ratatui::{
    Terminal,
    backend::TestBackend,
    style::{Color, Style},
    text::Span,
};
use std::os::unix::fs::PermissionsExt;
use time::{Date, Month, PrimitiveDateTime, Time};
use tokio::sync::mpsc;

fn at() -> OffsetDateTime {
    PrimitiveDateTime::new(
        Date::from_calendar_date(2026, Month::December, 10).unwrap(),
        Time::from_hms_milli(18, 38, 0, 123).unwrap(),
    )
    .assume_utc()
}

fn node(session: SessionId, branch: BranchId, role: Role, text: &str) -> ConversationNode {
    ConversationNode {
        step_ms: None,
        id: NodeId::new(),
        session_id: session,
        branch_id: branch,
        parent: None,
        payload: NodePayload::Message(Message::text(role, text)),
        created_at: 1,
    }
}

fn client(session: SessionId, branch: BranchId, run: RunId) -> Client {
    Client {
        fullscreen: true,
        term: Some("xterm-kitty".into()),
        term_program: None,
        capabilities: TerminalCapabilities {
            images: Some(crate::terminal_caps::ImageProtocol::Kitty),
            true_color: true,
            hyperlinks: true,
        },
        session: Some(session),
        branch: Some(branch),
        run: Some((run, RunState::Running)),
        scroll: 7,
        copy_error: None,
    }
}

fn written(report: &Report<'_>, limit: usize) -> String {
    let mut out = Vec::new();
    write_limited(&mut out, report, limit).unwrap();
    String::from_utf8(out).unwrap()
}

/// An attached chat whose state directory is a fresh temporary directory, drawn once at 60x20.
fn chat_with_state() -> (App, tempfile::TempDir) {
    let state = tempfile::tempdir().unwrap();
    let mut app = attached();
    app.paths = Some(RuntimePaths::new(state.path(), state.path().join("config")).unwrap());
    let branch = app.branch.clone().unwrap();
    let nodes = vec![
        node(
            branch.session_id,
            branch.id,
            Role::User,
            "Prompt about opal",
        ),
        node(
            branch.session_id,
            branch.id,
            Role::Assistant,
            "Reply about jade",
        ),
    ];
    app.update(Update::History {
        branch,
        nodes,
        older: false,
        summaries: Vec::new(),
        names: Default::default(),
    });
    app.fullscreen = true;
    draw(&mut app, 60, 20);
    (app, state)
}

fn draw(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

fn log_path(state: &tempfile::TempDir) -> PathBuf {
    state.path().join("logs").join(FILE_NAME)
}

fn read_log(state: &tempfile::TempDir) -> String {
    fs::read_to_string(log_path(state)).unwrap()
}

/// The transcript rows as text, trimmed, at a width that keeps a temporary path on one row.
fn transcript_text(app: &mut App) -> Vec<String> {
    app.transcript
        .rows(400)
        .iter()
        .map(|line| line.to_string().trim_end().to_owned())
        .collect()
}

fn submit_debug(app: &mut App, actions: &mpsc::Sender<Action>) {
    app.editor.set_text("/debug").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), actions);
}

fn debug_key(code: char, modifiers: KeyModifiers) -> KeyEvent {
    key(KeyCode::Char(code), modifiers)
}

const SHIFT_CTRL: KeyModifiers = KeyModifiers::SHIFT.union(KeyModifiers::CONTROL);

/// Another chat in the attached chat's folder.
fn other_chat(app: &App, name: &str) -> Session {
    let id = SessionId::new();
    Session {
        id,
        root_id: id,
        name: name.into(),
        ..app.session.clone().unwrap()
    }
}

fn picker_row(session: Session, ephemeral: bool, first_prompt: &str) -> PickerRow {
    PickerRow {
        ephemeral,
        shell: None,
        session,
        run: None,
        goal: None,
        first_prompt: Some(first_prompt.into()),
        message_count: 1,
        coordination: Default::default(),
    }
}

/// Select a picker row and confirm its deletion, as Ctrl+D then `y` do.
fn delete_picker_row(app: &mut App, id: SessionId, actions: &mpsc::Sender<Action>) {
    app.selected = app
        .filtered_rows()
        .iter()
        .position(|row| row.session.id == id)
        .unwrap();
    app.key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), actions);
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), actions);
}

fn rows_section(log: &str) -> &str {
    log.split("=== All rendered lines with visible widths ===\n")
        .nth(1)
        .and_then(|rest| rest.split("\n\n=== Agent messages").next())
        .unwrap()
}

#[test]
fn the_log_holds_the_upstream_three_parts_then_the_client_state() {
    let (session, branch, run) = (SessionId::new(), BranchId::new(), RunId::new());
    let lines = [
        Line::from(vec![
            Span::styled("Hi", Style::new().fg(Color::Indexed(4))),
            Span::raw(" 界 \"q\""),
        ]),
        Line::raw(""),
    ];
    let messages = [
        node(session, branch, Role::User, "first"),
        node(session, branch, Role::Assistant, "second\nline"),
    ];
    let report = Report {
        at: at(),
        size: (100, 32),
        lines: &lines,
        links: &[],
        messages: &messages,
        ephemeral: false,
        lists_ephemeral: false,
        client: client(session, branch, run),
    };
    let expected = format!(
        "Debug output at 2026-12-10T18:38:00.123Z\n\
         Terminal: 100x32\n\
         Total lines: 2\n\
         \n\
         === All rendered lines with visible widths ===\n\
         [0] (w={}) {}\n\
         [1] (w=0) {}\n\
         \n\
         === Agent messages (JSONL) ===\n\
         {}\n\
         {}\n\
         \n\
         === Quip client state ===\n\
         version: {}  protocol: {PROTOCOL_VERSION}  mode: fullscreen\n\
         term: TERM=xterm-kitty TERM_PROGRAM=  capabilities: images=kitty hyperlinks=true truecolor=true\n\
         session: {session}  branch: {branch}  run: {run} running  scroll: 7  ephemeral: false\n",
        lines[0].width(),
        serde_json::to_string(&line_to_ansi(&lines[0], 100, None).0).unwrap(),
        serde_json::to_string(&line_to_ansi(&lines[1], 100, None).0).unwrap(),
        serde_json::to_string(&messages[0]).unwrap(),
        serde_json::to_string(&messages[1]).unwrap(),
        env!("CARGO_PKG_VERSION"),
    );
    assert_eq!(written(&report, MAX_LOG_BYTES), expected);
    // Rows keep their escape sequences, JSON-escaped as `JSON.stringify` does.
    assert!(expected.contains(r#"[0] (w=9) "\u001b[0m"#));
    assert!(expected.contains(r#"Hi\u001b[0m"#));
    assert!(expected.contains(r#" 界 \"q\"\u001b[0m""#));
}

#[test]
fn rows_are_logged_with_their_links_as_drawn() {
    let (session, branch, run) = (SessionId::new(), BranchId::new(), RunId::new());
    let lines = [Line::raw("see docs"), Line::raw("plain")];
    let links = [Some(std::sync::Arc::from([crate::links::LinkSpan {
        start: 4,
        end: 8,
        target: std::sync::Arc::from("https://e.example"),
    }]))];
    let report = Report {
        at: at(),
        size: (100, 32),
        lines: &lines,
        links: &links,
        messages: &[],
        ephemeral: false,
        lists_ephemeral: false,
        client: client(session, branch, run),
    };
    let log = written(&report, MAX_LOG_BYTES);
    assert!(
        log.contains(r#"[0] (w=8) "\u001b[0msee \u001b]8;;https://e.example\u001b\\docs\u001b]8;;\u001b\\\u001b[0m""#),
        "{log}"
    );
    assert!(
        log.contains(r#"[1] (w=5) "\u001b[0mplain\u001b[0m""#),
        "{log}"
    );
}

#[test]
fn rows_are_cut_at_the_terminal_width_as_they_are_drawn() {
    let (session, branch, run) = (SessionId::new(), BranchId::new(), RunId::new());
    let lines = [Line::raw("abcdefghijklmnop"), Line::raw("界界界界界界")];
    let mut report = Report {
        at: at(),
        size: (11, 5),
        lines: &lines,
        links: &[],
        messages: &[],
        ephemeral: false,
        lists_ephemeral: false,
        client: client(session, branch, run),
    };
    let log = written(&report, MAX_LOG_BYTES);
    assert!(log.contains(
        "=== All rendered lines with visible widths ===\n\
         [0] (w=11) \"\\u001b[0mabcdefghijk\\u001b[0m\"\n\
         [1] (w=10) \"\\u001b[0m界界界界界\\u001b[0m\"\n\n"
    ));
    // Left-out rows keep the widths drawn.
    report.lists_ephemeral = true;
    let log = written(&report, MAX_LOG_BYTES);
    assert!(log.contains(
        "[0] (w=11) \"<omitted: ephemeral chat>\"\n\
         [1] (w=10) \"<omitted: ephemeral chat>\"\n\n"
    ));
}

#[test]
fn a_detached_client_names_no_session_and_escapes_its_terminal_variables() {
    let report = Report {
        at: at(),
        size: (80, 24),
        lines: &[],
        links: &[],
        messages: &[],
        ephemeral: false,
        lists_ephemeral: false,
        client: Client {
            fullscreen: false,
            term: Some("xterm\u{1b}[31m".into()),
            term_program: Some("iTerm.app".into()),
            capabilities: TerminalCapabilities::default(),
            session: None,
            branch: None,
            run: None,
            scroll: 0,
            copy_error: Some("pbcopy\u{1b}[31m failed".into()),
        },
    };
    assert_eq!(
        written(&report, MAX_LOG_BYTES),
        format!(
            "Debug output at 2026-12-10T18:38:00.123Z\n\
             Terminal: 80x24\n\
             Total lines: 0\n\
             \n\
             === All rendered lines with visible widths ===\n\
             \n\
             === Agent messages (JSONL) ===\n\
             \n\
             === Quip client state ===\n\
             version: {}  protocol: {PROTOCOL_VERSION}  mode: regular\n\
             term: TERM=xterm\\u{{1b}}[31m TERM_PROGRAM=iTerm.app  capabilities: images=none hyperlinks=false truecolor=false\n\
             session: none  branch: none  run: none  scroll: 0  ephemeral: false\n\
             last copy error: \"pbcopy\\u001b[31m failed\"\n",
            env!("CARGO_PKG_VERSION"),
        )
    );
}

#[test]
fn a_message_line_over_a_mebibyte_keeps_only_its_id_and_size() {
    let (session, branch, run) = (SessionId::new(), BranchId::new(), RunId::new());
    let large = node(session, branch, Role::User, &"x".repeat(MAX_MESSAGE_LINE));
    let small = node(session, branch, Role::Assistant, "after");
    let size = serde_json::to_string(&large).unwrap().len();
    let messages = [large.clone(), small.clone()];
    let report = Report {
        at: at(),
        size: (80, 24),
        lines: &[],
        links: &[],
        messages: &messages,
        ephemeral: false,
        lists_ephemeral: false,
        client: client(session, branch, run),
    };
    let log = written(&report, MAX_LOG_BYTES);
    let section = log
        .split("=== Agent messages (JSONL) ===\n")
        .nth(1)
        .unwrap();
    let mut rows = section.lines();
    assert_eq!(
        rows.next().unwrap(),
        format!(r#"{{"id":"{}","omitted_bytes":{size}}}"#, large.id)
    );
    assert_eq!(rows.next().unwrap(), serde_json::to_string(&small).unwrap());
    assert!(!log.contains("xxxx"));
}

#[test]
fn messages_stop_with_a_truncation_line_at_the_size_limit() {
    let (session, branch, run) = (SessionId::new(), BranchId::new(), RunId::new());
    let messages = [
        node(session, branch, Role::User, "first"),
        node(session, branch, Role::Assistant, "second"),
        node(session, branch, Role::User, "third"),
    ];
    let report = Report {
        at: at(),
        size: (80, 24),
        lines: &[],
        links: &[],
        messages: &messages,
        ephemeral: false,
        lists_ephemeral: false,
        client: client(session, branch, run),
    };
    let full = written(&report, MAX_LOG_BYTES);
    let first = serde_json::to_string(&messages[0]).unwrap();
    // Room for everything up to the first message and its newline, and nothing more.
    let limit = full.find(&first).unwrap() + first.len() + 1;
    let log = written(&report, limit);
    let section = log
        .split("=== Agent messages (JSONL) ===\n")
        .nth(1)
        .unwrap();
    assert!(
        section.starts_with(&format!(
            "{first}\n<truncated>\n\n=== Quip client state ===\n"
        )),
        "{section}"
    );
    assert!(!log.contains("second"));
}

#[test]
fn an_ephemeral_chat_keeps_only_row_widths() {
    let (session, branch, run) = (SessionId::new(), BranchId::new(), RunId::new());
    let lines = [Line::raw("secret prompt"), Line::raw("")];
    let messages = [node(session, branch, Role::User, "secret prompt")];
    let report = Report {
        at: at(),
        size: (80, 24),
        lines: &lines,
        links: &[],
        messages: &messages,
        ephemeral: true,
        lists_ephemeral: false,
        client: client(session, branch, run),
    };
    let log = written(&report, MAX_LOG_BYTES);
    assert!(log.contains(
        "=== All rendered lines with visible widths ===\n\
         [0] (w=13) \"<omitted: ephemeral chat>\"\n\
         [1] (w=0) \"<omitted: ephemeral chat>\"\n\
         \n\
         === Agent messages (JSONL) ===\n\
         <omitted: ephemeral chat>\n\
         \n\
         === Quip client state ===\n"
    ));
    assert!(log.ends_with("ephemeral: true\n"));
    assert!(!log.contains("secret"));
}

#[test]
fn saving_replaces_the_log_with_a_private_file_in_a_private_directory() {
    let state = tempfile::tempdir().unwrap();
    let (session, branch, run) = (SessionId::new(), BranchId::new(), RunId::new());
    let mut report = Report {
        at: at(),
        size: (80, 24),
        lines: &[],
        links: &[],
        messages: &[],
        ephemeral: false,
        lists_ephemeral: false,
        client: client(session, branch, run),
    };
    let path = save(state.path(), &report).unwrap();
    assert_eq!(path, log_path(&state));
    report.size = (120, 40);
    assert_eq!(save(state.path(), &report).unwrap(), path);
    assert!(read_log(&state).contains("Terminal: 120x40\n"));
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(&state.path().join("logs")), 0o700);
    // Only the log remains: the temporary file was renamed into place.
    let entries: Vec<_> = fs::read_dir(state.path().join("logs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, [FILE_NAME]);
}

#[test]
fn the_debug_command_records_the_screen_and_adds_the_upstream_notice() {
    let (mut app, state) = chat_with_state();
    let (tx, mut rx) = mpsc::channel(4);
    let expected = app.composed_lines(60, 20);
    for ch in "/debug".chars() {
        app.key(key(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(rx.try_recv().is_err(), "/debug stays in the client");
    assert_eq!(app.editor.text(), "");
    app.editor.history_previous();
    assert_eq!(app.editor.text(), "/debug");
    assert!(app.editor.queued.is_none());
    app.editor.history_next();
    assert!(app.editor.is_empty());

    let log = read_log(&state);
    assert!(log.starts_with("Debug output at "));
    assert!(log.contains(&format!(
        "\nTerminal: 60x20\nTotal lines: {}\n\n=== All rendered lines with visible widths ===\n",
        expected.len()
    )));
    // The rows are those of the screen before the notice, with the editor already cleared.
    for (index, line) in expected.iter().enumerate() {
        let (text, width) = line_to_ansi(line, 60, None);
        let row = format!(
            "[{index}] (w={width}) {}\n",
            serde_json::to_string(&text).unwrap()
        );
        assert!(log.contains(&row), "missing {row}");
    }
    // Narrow startup help wraps before the screen or the log can cut it.
    assert!(expected.iter().all(|line| line.width() <= 60));
    assert!(rows_section(&log).contains("resources."));
    for row in rows_section(&log).lines() {
        let width: usize = row
            .split_once("(w=")
            .and_then(|(_, rest)| rest.split_once(')'))
            .and_then(|(width, _)| width.parse().ok())
            .unwrap();
        assert!(width <= 60, "{row}");
    }
    assert!(log.contains("Prompt about opal"));
    for node in &app.nodes {
        assert!(log.contains(&format!("{}\n", serde_json::to_string(node).unwrap())));
    }
    assert!(log.contains("  mode: fullscreen\n"));
    assert!(log.contains(&format!(
        "session: {}  branch: {}  run: none  scroll: ",
        app.session.as_ref().unwrap().id,
        app.branch.as_ref().unwrap().id
    )));
    assert!(log.ends_with("ephemeral: false\n"));

    // The upstream `Spacer(1)`, then `Text` padded one column and one row.
    let state_dir = &app.paths.as_ref().unwrap().state;
    let path = state_dir.join("logs").join(FILE_NAME);
    let path = path.to_string_lossy().into_owned();
    let rows = transcript_text(&mut app);
    assert_eq!(
        rows[rows.len() - 5..],
        [
            String::new(),
            String::new(),
            " ✓ Debug log written".into(),
            format!(" {path}"),
            String::new(),
        ]
    );
    let style = |app: &mut App, text: &str| {
        app.transcript
            .rows(400)
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.contains(text))
            .map(|span| span.style)
            .unwrap()
    };
    assert_eq!(style(&mut app, "✓ Debug log written"), role("accent"));
    assert_eq!(style(&mut app, &path), role("muted"));
    assert!(
        draw(&mut app, 60, 20)
            .iter()
            .any(|row| row.contains("✓ Debug log written"))
    );
}

static TMUX_ASKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn tmux_forwarding_links() -> Option<String> {
    TMUX_ASKED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Some("RGB,hyperlinks".into())
}

/// Inside tmux, links depend on tmux's answer, which `/debug` is the first
/// to need, so it asks tmux once and records what it said.
#[test]
fn the_debug_command_asks_tmux_for_links_once() {
    use crate::terminal_caps::{Detector, Environment};
    use std::sync::atomic::Ordering;

    let (mut app, state) = chat_with_state();
    app.detect_terminal(Detector::new(
        Environment::of(&[("TMUX", "/tmp/tmux")]),
        tmux_forwarding_links,
    ));
    assert_eq!(TMUX_ASKED.load(Ordering::SeqCst), 0);
    let (tx, _rx) = mpsc::channel(4);
    for _ in 0..2 {
        submit_debug(&mut app, &tx);
        assert!(
            read_log(&state)
                .contains("  capabilities: images=none hyperlinks=true truecolor=false\n")
        );
    }
    assert_eq!(TMUX_ASKED.load(Ordering::SeqCst), 1);
}

#[test]
fn debug_with_arguments_stays_with_a_template_named_debug() {
    let (mut app, state) = chat_with_state();
    let session_id = app.session.as_ref().unwrap().id;
    app.update(Update::Resources {
        session_id,
        inventory: ResourceInventory {
            templates: vec![PromptTemplateInfo {
                name: "debug".into(),
                description: "Debug a failure".into(),
                argument_hint: None,
                path: "/project/.quip/prompts/debug.md".into(),
                scope: Default::default(),
            }],
            ..ResourceInventory::default()
        },
    });
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text(" \u{feff}/debug\t\n").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(rx.try_recv().is_err());
    assert!(log_path(&state).exists());
    assert_eq!(app.editor.text(), "");

    app.editor.set_text("/debug the flaky test").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(matches!(
        rx.try_recv().unwrap(),
        Action::Submit { text, .. } if text == "/debug the flaky test"
    ));
}

#[test]
fn debug_works_while_a_command_is_pending_or_a_turn_runs() {
    let (mut app, state) = chat_with_state();
    app.run = Some(running(&app));
    app.pending = true;
    let (tx, mut rx) = mpsc::channel(4);
    submit_debug(&mut app, &tx);
    assert!(rx.try_recv().is_err());
    assert!(app.pending);
    let log = read_log(&state);
    assert!(log.contains(&format!(
        "  run: {} running  ",
        app.run.as_ref().unwrap().id
    )));
}

#[test]
fn alt_enter_queues_debug_as_a_follow_up_during_a_turn_as_upstream_does() {
    let (mut app, state) = chat_with_state();
    app.run = Some(running(&app));
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text("/debug").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::ALT), &tx);
    assert!(matches!(
        rx.try_recv().unwrap(),
        Action::QueueInput { kind: QueuedInputKind::FollowUp, text, .. } if text == "/debug"
    ));
    assert!(!log_path(&state).exists());
    assert!(app.editor.is_empty());
    // The upstream `handleFollowUp` keeps it in the input history.
    app.update(Update::Accepted);
    app.editor.history_previous();
    assert_eq!(app.editor.text(), "/debug");
    // Recalling the literal follow-up keeps it a message.
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(matches!(
        rx.try_recv().unwrap(),
        Action::QueueInput { kind: QueuedInputKind::Steering, literal: true, text, .. } if text == "/debug"
    ));
    assert!(!log_path(&state).exists());
    app.update(Update::Accepted);

    // Enter on a freshly typed command during the turn still writes the log.
    app.editor.insert("/debug").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(log_path(&state).exists());
    assert!(rx.try_recv().is_err());
    fs::remove_file(log_path(&state)).unwrap();

    // With no turn running, Alt+Enter is Enter.
    app.run = None;
    app.editor.set_text("/debug").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::ALT), &tx);
    assert!(log_path(&state).exists());
    assert!(rx.try_recv().is_err());
    fs::remove_file(log_path(&state)).unwrap();

    // During compaction upstream queues the follow-up. Quip queues nothing then, so the draft waits.
    app.editor.set_text("/compact").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(matches!(rx.try_recv().unwrap(), Action::Compact(_)));
    assert!(app.compaction.is_some());
    app.editor.set_text("/debug").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::ALT), &tx);
    assert_eq!(app.editor.text(), "/debug");
    assert!(!log_path(&state).exists());
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(log_path(&state).exists());
    assert!(app.editor.is_empty());
    assert!(rx.try_recv().is_err());
}

#[test]
fn shift_ctrl_d_writes_the_log_over_the_tree_settings_and_search() {
    let (mut app, state) = chat_with_state();
    let (tx, mut rx) = mpsc::channel(4);
    let shift_ctrl = KeyModifiers::SHIFT | KeyModifiers::CONTROL;

    app.editor.set_text("/tree").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(matches!(rx.try_recv().unwrap(), Action::ReadTree { .. }));
    assert!(app.tree.is_some());
    assert!(!app.key(debug_key('d', shift_ctrl), &tx));
    assert!(app.tree.is_some(), "the tree stays open");
    assert!(log_path(&state).exists());
    app.tree = None;
    app.pending = false;
    fs::remove_file(log_path(&state)).unwrap();

    app.settings = Some(super::super::settings::test_modal());
    // Some terminals report the shifted letter instead of the Shift flag.
    app.key(debug_key('D', KeyModifiers::CONTROL), &tx);
    assert!(app.settings.is_some(), "settings stay open");
    assert!(log_path(&state).exists());
    app.settings = None;
    fs::remove_file(log_path(&state)).unwrap();

    app.key(key(KeyCode::Char('f'), shift_ctrl), &tx);
    assert!(app.search.is_some());
    app.key(debug_key('D', shift_ctrl), &tx);
    assert!(app.search.is_some(), "search stays open");
    assert!(log_path(&state).exists());
    app.search = None;
    fs::remove_file(log_path(&state)).unwrap();

    // Keys wait while a chat opens or queued messages are restored, but this one does not.
    app.switching = true;
    app.key(debug_key('d', shift_ctrl), &tx);
    assert!(log_path(&state).exists());
    app.switching = false;
    fs::remove_file(log_path(&state)).unwrap();
    app.restoring_inputs = true;
    app.key(debug_key('d', shift_ctrl), &tx);
    assert!(log_path(&state).exists());
    app.restoring_inputs = false;
    fs::remove_file(log_path(&state)).unwrap();

    // Without Shift, or with Alt as well, the key is not the upstream debug key.
    assert!(!app.key(debug_key('d', shift_ctrl | KeyModifiers::ALT), &tx));
    assert!(!log_path(&state).exists());
    assert!(app.editor.is_empty());
    assert!(
        app.key(debug_key('d', KeyModifiers::CONTROL), &tx),
        "Ctrl+D still exits"
    );
    assert!(!log_path(&state).exists());
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_zero_width_resize_keeps_the_last_known_size() {
    let (mut app, state) = chat_with_state();
    let (tx, _rx) = mpsc::channel(4);
    app.event(Event::Resize(0, 9), &tx);
    submit_debug(&mut app, &tx);
    assert!(read_log(&state).contains("\nTerminal: 60x20\n"));
    app.event(Event::Resize(90, 30), &tx);
    submit_debug(&mut app, &tx);
    assert!(read_log(&state).contains("\nTerminal: 90x30\n"));
}

#[test]
fn an_unwritable_state_directory_shows_the_error_and_adds_nothing() {
    let (mut app, state) = chat_with_state();
    fs::write(state.path().join("logs"), "not a directory").unwrap();
    let before = transcript_text(&mut app);
    let (tx, _rx) = mpsc::channel(4);
    submit_debug(&mut app, &tx);
    assert!(
        app.status.starts_with("Debug log failed: "),
        "{}",
        app.status
    );
    assert_eq!(transcript_text(&mut app), before);

    // A later success clears the failure.
    fs::remove_file(state.path().join("logs")).unwrap();
    submit_debug(&mut app, &tx);
    assert!(app.status.is_empty());
    assert!(log_path(&state).exists());
}

#[test]
fn an_ephemeral_chat_writes_widths_without_its_content() {
    let (mut app, state) = chat_with_state();
    app.ephemeral = true;
    let (tx, _rx) = mpsc::channel(4);
    submit_debug(&mut app, &tx);
    let log = read_log(&state);
    assert!(!log.contains("opal"));
    assert!(!log.contains("jade"));
    assert!(log.contains("\n[0] (w="));
    assert!(log.contains("=== Agent messages (JSONL) ===\n<omitted: ephemeral chat>\n\n"));
    assert!(log.ends_with("ephemeral: true\n"));
}

#[test]
fn the_resume_picker_over_a_chat_leaves_out_the_rows_that_name_an_ephemeral_chat() {
    let (mut app, state) = chat_with_state();
    let current = app.session.clone().unwrap();
    let unnamed = other_chat(&app, "");
    let named = other_chat(&app, "Secret name");
    let rows = || {
        vec![
            picker_row(current.clone(), false, "Prompt about opal"),
            picker_row(unnamed.clone(), true, "EPHEMERALSECRET prompt"),
            picker_row(named.clone(), true, "hidden first prompt"),
        ]
    };
    let (tx, mut rx) = mpsc::channel(4);
    app.update(Update::Picker(rows()));
    app.picker_all = true;
    let shown = draw(&mut app, 100, 30).join("\n");
    assert!(shown.contains("EPHEMERALSECRET prompt"), "{shown}");
    assert!(shown.contains("Secret name"), "{shown}");

    app.key(debug_key('d', SHIFT_CTRL), &tx);
    let log = read_log(&state);
    assert!(!log.contains("EPHEMERALSECRET"), "{log}");
    assert!(!log.contains("Secret name"), "{log}");
    for row in rows_section(&log).lines() {
        assert!(row.ends_with(" \"<omitted: ephemeral chat>\""), "{row}");
    }
    // The attached chat is persistent, so its messages stay.
    assert!(log.contains("Reply about jade"), "{log}");
    assert!(log.ends_with("ephemeral: false\n"), "{log}");

    // Its rename prompt shows the name in the query.
    app.selected = app
        .filtered_rows()
        .iter()
        .position(|row| row.session.id == named.id)
        .unwrap();
    app.key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), &tx);
    assert_eq!(app.editor.text(), "Secret name");
    app.key(debug_key('d', SHIFT_CTRL), &tx);
    assert!(!read_log(&state).contains("Secret name"));
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);

    // After the last ephemeral row is deleted, the header names it for a moment.
    app.update(Update::Picker(vec![
        picker_row(current.clone(), false, "Prompt about opal"),
        picker_row(named.clone(), true, "hidden first prompt"),
    ]));
    app.picker_all = true;
    delete_picker_row(&mut app, named.id, &tx);
    assert!(matches!(
        rx.try_recv().unwrap(),
        Action::Delete {
            ephemeral: true,
            ..
        }
    ));
    let mut deleted = named.clone();
    deleted.archived = true;
    app.update(Update::Deleted(deleted));
    assert!(app.rows.iter().all(|row| !row.ephemeral));
    let shown = draw(&mut app, 100, 30).join("\n");
    assert!(shown.contains("Deleted chat Secret name."), "{shown}");
    app.key(debug_key('d', SHIFT_CTRL), &tx);
    assert!(!read_log(&state).contains("Secret name"));
    // Once the header clears, the picker's rows are written.
    app.picker_flash = None;
    app.key(debug_key('d', SHIFT_CTRL), &tx);
    let log = read_log(&state);
    assert!(log.contains("Resume Session"), "{log}");

    // A persistent chat's deletion is written as shown.
    let old = other_chat(&app, "Old plans");
    app.update(Update::Picker(vec![
        picker_row(current.clone(), false, "Prompt about opal"),
        picker_row(old.clone(), false, "old prompt"),
    ]));
    app.picker_all = true;
    delete_picker_row(&mut app, old.id, &tx);
    assert!(matches!(
        rx.try_recv().unwrap(),
        Action::Delete {
            ephemeral: false,
            ..
        }
    ));
    let mut deleted = old;
    deleted.archived = true;
    app.update(Update::Deleted(deleted));
    app.key(debug_key('d', SHIFT_CTRL), &tx);
    assert!(read_log(&state).contains("Deleted chat Old plans."));

    // Back in the chat, the ephemeral rows are off screen and the transcript is written.
    app.update(Update::Picker(rows()));
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.screen == super::super::Screen::Chat);
    app.key(debug_key('d', SHIFT_CTRL), &tx);
    let log = read_log(&state);
    assert!(rows_section(&log).contains("opal"), "{log}");
    assert!(!log.contains("EPHEMERALSECRET"), "{log}");
    assert!(rx.try_recv().is_err());
}

#[test]
fn without_a_chat_neither_the_key_nor_debug_writes_the_log() {
    // Deleting the attached ephemeral chat leaves no chat, and its name in the status line.
    let (mut app, state) = chat_with_state();
    app.ephemeral = true;
    app.session.as_mut().unwrap().name = "Secret scratch".into();
    let session = app.session.clone().unwrap();
    let other = other_chat(&app, "Kept");
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text("/delete").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(matches!(
        rx.try_recv().unwrap(),
        Action::Delete {
            ephemeral: true,
            ..
        }
    ));
    let mut deleted = session;
    deleted.archived = true;
    app.update(Update::Deleted(deleted));
    assert!(app.session.is_none() && !app.ephemeral);
    assert_eq!(app.status, "Deleted chat Secret scratch.");
    app.key(debug_key('d', SHIFT_CTRL), &tx);
    assert!(!log_path(&state).exists());
    app.editor.set_text("/debug").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(app.status, NO_CHAT);
    assert_eq!(app.editor.text(), "/debug");
    assert!(!log_path(&state).exists());

    // The picker that follows stands alone, as `quip resume` opens it. The upstream `--resume` selector
    // has no debug key, and the key does not reach the picker's Ctrl+D either.
    app.update(Update::Picker(vec![picker_row(
        other,
        false,
        "kept prompt",
    )]));
    assert!(app.screen == super::super::Screen::Picker);
    assert_eq!(app.status, "Deleted chat Secret scratch.");
    for event in [
        debug_key('d', SHIFT_CTRL),
        debug_key('D', KeyModifiers::CONTROL),
    ] {
        assert!(!app.key(event, &tx));
        assert!(app.picker_delete.is_none());
        assert_eq!(app.status, "Deleted chat Secret scratch.");
        assert!(!log_path(&state).exists());
    }
    assert!(rx.try_recv().is_err());
}

#[test]
fn renaming_another_chat_in_the_picker_leaves_its_name_out_of_the_open_chat() {
    let (mut app, state) = chat_with_state();
    let current = app.session.clone().unwrap();
    let scratch = other_chat(&app, "");
    app.update(Update::Picker(vec![
        picker_row(current.clone(), false, "Prompt about opal"),
        picker_row(scratch.clone(), true, "scratch prompt"),
    ]));
    app.picker_all = true;
    app.selected = app
        .filtered_rows()
        .iter()
        .position(|row| row.session.id == scratch.id)
        .unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    app.key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), &tx);
    app.editor.set_text("Secret name").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let Action::Rename {
        session,
        name,
        ephemeral,
    } = rx.try_recv().unwrap()
    else {
        panic!("expected a rename");
    };
    assert!(ephemeral);
    let renamed = Session { name, ..session };
    app.update(Update::Renamed(renamed));
    app.update(Update::Accepted);
    assert_eq!(app.rows[1].session.name, "Secret name");
    // As upstream does, a rename from the picker adds nothing to the open chat.
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.screen == super::super::Screen::Chat);
    assert!(
        !transcript_text(&mut app)
            .iter()
            .any(|row| row.contains("Secret name"))
    );
    submit_debug(&mut app, &tx);
    let log = read_log(&state);
    assert!(log.contains("opal"), "{log}");
    assert!(!log.contains("Secret name"), "{log}");

    // Renaming the open chat itself still says so.
    app.update(Update::Renamed(Session {
        name: "New name".into(),
        ..current
    }));
    assert!(
        transcript_text(&mut app)
            .iter()
            .any(|row| row.contains("Chat renamed to New name"))
    );
    assert!(rx.try_recv().is_err());
}
