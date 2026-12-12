//! The reference agent 1.8.0's startup trust dialog (`project-trust.js`
//! through `extension-selector.js`), its `trust-selector.js` and its
//! `renderProjectTrustWarningIfNeeded`, with Quip's resource lines.

use super::*;
use crate::app::tests::{attached, key, running};
use crossterm::event::{KeyCode, KeyModifiers};
use quip_types::{
    ChangedPart, DecisionSource, DefaultProjectTrust, FolderDecision, ProjectResourceKind, Run,
    SavedTrustDecision, TrustPromptReason,
};
use ratatui::{Terminal, backend::TestBackend};

fn resource(
    kind: ProjectResourceKind,
    name: &str,
    source: &str,
    summary: &str,
    state: ResourceTrustState,
) -> ProjectResourceInfo {
    let prefix = match kind {
        ProjectResourceKind::Extension => "extension",
        _ => "mcp",
    };
    ProjectResourceInfo {
        id: format!("{prefix}/{name}"),
        kind,
        name: name.into(),
        source: source.into(),
        summary: summary.into(),
        state,
        admitted: false,
    }
}

/// A first-seen folder with a new server, a changed extension and a server
/// that can never start.
fn view(session_id: SessionId) -> ProjectTrustView {
    ProjectTrustView {
        session_id,
        root: "/work/foo".into(),
        parent: Some("/work".into()),
        saved: None,
        session_grant: None,
        folder: FolderDecision {
            trusted: false,
            source: DecisionSource::Undecided,
        },
        effective_trusted: false,
        child_of: None,
        policy: DefaultProjectTrust::Ask,
        prompt: Some(TrustPromptReason::FirstSeen),
        manifest_digest: "sha256:one".into(),
        resources: vec![
            resource(
                ProjectResourceKind::McpStdio,
                "notes",
                ".quip/mcp.json",
                "./server.sh --stdio",
                ResourceTrustState::New,
            ),
            resource(
                ProjectResourceKind::Extension,
                "lint",
                ".quip/extensions/lint",
                ".quip/extensions/lint",
                ResourceTrustState::Changed {
                    parts: vec![ChangedPart::Executable],
                },
            ),
            resource(
                ProjectResourceKind::McpHttp,
                "docs",
                ".quip/mcp.json",
                "https://host/mcp",
                ResourceTrustState::Invalid {
                    reason: "define authenticated servers in ~/.quip/settings.toml".into(),
                },
            ),
        ],
        omitted_resources: 0,
        diagnostics: Vec::new(),
        store_problem: None,
    }
}

/// The folder trusted, with `lint` approved and `notes` new since.
fn changed_view(session_id: SessionId) -> ProjectTrustView {
    let mut view = view(session_id);
    view.saved = Some(SavedTrustDecision {
        path: view.root.clone(),
        trusted: true,
        inherited: false,
    });
    view.folder = FolderDecision {
        trusted: true,
        source: DecisionSource::Record {
            path: view.root.clone(),
        },
    };
    view.effective_trusted = true;
    view.prompt = Some(TrustPromptReason::Changed);
    view.manifest_digest = "sha256:two".into();
    view.resources[1].state = ResourceTrustState::Approved;
    view.resources[1].admitted = true;
    view
}

fn text(lines: &[Line<'_>]) -> Vec<String> {
    lines
        .iter()
        .map(|line| line.to_string().trim_end().to_owned())
        .collect()
}

fn screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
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

fn rule(width: usize) -> String {
    "─".repeat(width)
}

fn press(app: &mut App, code: KeyCode, actions: &mpsc::Sender<Action>) -> bool {
    app.key(key(code, KeyModifiers::NONE), actions)
}

fn choice(action: Action) -> Choice {
    match action {
        Action::TrustChoice(choice) => *choice,
        _ => panic!("expected a trust choice"),
    }
}

/// The question's rows at 80 columns, as `project-trust.js` asks through
/// the extension selector.
fn question_rows() -> Vec<String> {
    [
        rule(80).as_str(),
        "",
        " Trust project folder?",
        " /work/foo",
        "",
        " This allows Quip to start project MCP servers and execute project extensions.",
        "",
        " new      MCP server notes: ./server.sh --stdio",
        " changed  extension lint: .quip/extensions/lint",
        " invalid  MCP server docs: define authenticated servers in",
        " ~/.quip/settings.toml",
        "",
        " → Trust",
        "   Trust parent folder (/work)",
        "   Trust (this session only)",
        "   Do not trust",
        "   Do not trust (this session only)",
        "",
        " ↑↓ navigate  enter select  escape/ctrl+c cancel",
        "",
        rule(80).as_str(),
    ]
    .map(str::to_owned)
    .to_vec()
}

#[test]
fn before_any_chat_the_question_is_the_whole_screen() {
    let mut app = App::default();
    let id = SessionId::new();
    app.update(Update::TrustQuestion {
        view: Box::new(view(id)),
        status: None,
    });
    assert!(app.trust_startup());
    let mut expected = question_rows();
    expected.extend(std::iter::repeat_n(String::new(), 4));
    assert_eq!(screen(&mut app, 80, 25), expected);

    // Text wraps at word boundaries with one column of padding.
    assert_eq!(
        text(&app.trust_rows(40).unwrap()),
        [
            rule(40).as_str(),
            "",
            " Trust project folder?",
            " /work/foo",
            "",
            " This allows Quip to start project MCP",
            " servers and execute project",
            " extensions.",
            "",
            " new      MCP server notes: ./server.sh",
            " --stdio",
            " changed  extension lint:",
            " .quip/extensions/lint",
            " invalid  MCP server docs: define",
            " authenticated servers in",
            " ~/.quip/settings.toml",
            "",
            " → Trust",
            "   Trust parent folder (/work)",
            "   Trust (this session only)",
            "   Do not trust",
            "   Do not trust (this session only)",
            "",
            " ↑↓ navigate  enter select",
            " escape/ctrl+c cancel",
            "",
            rule(40).as_str(),
        ]
    );

    // A refused choice shows why below the dialog.
    app.update(Update::TrustQuestion {
        view: Box::new(view(id)),
        status: Some("fixture refusal".into()),
    });
    let rows = screen(&mut app, 80, 25);
    assert_eq!(rows[..21], question_rows()[..]);
    assert_eq!(rows[21], " fixture refusal");

    // The chat shown closes it.
    app.update(Update::TrustAnswered(id));
    assert!(!app.trust_open());
}

#[test]
fn the_question_leaves_out_the_parent_at_the_root_and_shows_at_most_eight_resources() {
    let mut app = App::default();
    let id = SessionId::new();
    let mut view = view(id);
    view.root = "/".into();
    view.parent = None;
    let new = view.resources[0].clone();
    view.resources = (0..10)
        .map(|index| ProjectResourceInfo {
            id: format!("mcp/s{index}"),
            name: format!("s{index}"),
            ..new.clone()
        })
        .collect();
    view.omitted_resources = 3;
    app.update(Update::TrustQuestion {
        view: Box::new(view),
        status: None,
    });
    let rows = text(&app.trust_rows(80).unwrap());
    assert_eq!(
        rows[7..21],
        [
            " new      MCP server s0: ./server.sh --stdio",
            " new      MCP server s1: ./server.sh --stdio",
            " new      MCP server s2: ./server.sh --stdio",
            " new      MCP server s3: ./server.sh --stdio",
            " new      MCP server s4: ./server.sh --stdio",
            " new      MCP server s5: ./server.sh --stdio",
            " new      MCP server s6: ./server.sh --stdio",
            " new      MCP server s7: ./server.sh --stdio",
            " … and 5 more. Run quip trust status for the full list.",
            "",
            " → Trust",
            "   Trust (this session only)",
            "   Do not trust",
            "   Do not trust (this session only)",
        ]
    );
}

#[test]
fn the_question_takes_every_key_and_sends_the_choice_for_what_it_shows() {
    let mut app = App {
        fullscreen: true,
        ..App::default()
    };
    let id = SessionId::new();
    let (tx, mut rx) = mpsc::channel(8);
    app.update(Update::TrustQuestion {
        view: Box::new(view(id)),
        status: None,
    });
    // Up stops at the first option; Down, `j` and `k` move.
    press(&mut app, KeyCode::Up, &tx);
    press(&mut app, KeyCode::Down, &tx);
    press(&mut app, KeyCode::Char('j'), &tx);
    press(&mut app, KeyCode::Char('k'), &tx);
    press(&mut app, KeyCode::Char('j'), &tx);
    // Typed text, paste, the search toggle and Ctrl+O do nothing.
    press(&mut app, KeyCode::Char('x'), &tx);
    app.key(
        key(
            KeyCode::Char('f'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        &tx,
    );
    app.key(key(KeyCode::Char('f'), KeyModifiers::CONTROL), &tx);
    let tools = app.tools;
    app.key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &tx);
    assert_eq!(app.tools, tools);
    assert!(app.search.is_none());
    assert!(app.editor.is_empty());
    assert!(rx.try_recv().is_err());
    assert_eq!(
        text(&app.trust_rows(80).unwrap())[12..17],
        [
            "   Trust",
            "   Trust parent folder (/work)",
            " → Trust (this session only)",
            "   Do not trust",
            "   Do not trust (this session only)",
        ]
    );

    assert!(!press(&mut app, KeyCode::Enter, &tx));
    assert_eq!(
        choice(rx.try_recv().unwrap()),
        Choice {
            session_id: id,
            choice: ProjectTrustChoice::TrustSession,
            root: "/work/foo".into(),
            digest: "sha256:one".into(),
        }
    );
    // Until the worker answers, keys wait.
    press(&mut app, KeyCode::Down, &tx);
    press(&mut app, KeyCode::Enter, &tx);
    press(&mut app, KeyCode::Esc, &tx);
    assert!(rx.try_recv().is_err());
    assert!(app.trust_open());

    // Drawn again for resources that changed: the selection stays.
    let mut changed = changed_view(id);
    changed.saved = None;
    app.update(Update::TrustQuestion {
        view: Box::new(changed),
        status: Some(crate::network::trust::CHANGED.into()),
    });
    assert_eq!(app.status, "Project resources changed; review them again.");
    press(&mut app, KeyCode::Down, &tx);
    press(&mut app, KeyCode::Enter, &tx);
    assert_eq!(
        choice(rx.try_recv().unwrap()),
        Choice {
            session_id: id,
            choice: ProjectTrustChoice::Untrust,
            root: "/work/foo".into(),
            digest: "sha256:two".into(),
        }
    );
}

#[test]
fn escape_or_ctrl_c_at_the_question_saves_nothing_and_never_exits() {
    for cancel in [
        key(KeyCode::Esc, KeyModifiers::NONE),
        key(KeyCode::Char('c'), KeyModifiers::CONTROL),
    ] {
        let mut app = App::default();
        let id = SessionId::new();
        let (tx, mut rx) = mpsc::channel(8);
        app.update(Update::TrustQuestion {
            view: Box::new(view(id)),
            status: None,
        });
        assert!(!app.key(cancel, &tx), "{cancel:?} exited");
        match rx.try_recv().unwrap() {
            Action::TrustCancel { session_id, digest } => {
                assert_eq!((session_id, digest.as_str()), (id, "sha256:one"));
            }
            _ => panic!("expected a cancel"),
        }
        // A second Ctrl+C waits for the chat as well.
        assert!(!app.key(cancel, &tx));
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn in_a_chat_the_question_takes_the_editors_place_above_the_footer() {
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(8);
    app.editor.set_text("my draft").unwrap();
    app.update(Update::TrustQuestion {
        view: Box::new(view(id)),
        status: None,
    });
    assert!(!app.trust_startup());
    let rows = screen(&mut app, 80, 40);
    let top = rows.iter().position(|row| *row == rule(80)).unwrap();
    assert_eq!(rows[top - 1], "");
    assert_eq!(rows[top..top + 21], question_rows()[..]);
    assert_eq!(
        rows[top + 21..],
        [
            "/project with spaces • A chat",
            "?/0                                                                     no-model"
        ]
    );
    assert!(!rows.iter().any(|row| row.contains("my draft")));
    // Ctrl+O still reaches the tool output, as in the reference selector.
    let tools = app.tools;
    app.key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &tx);
    assert_ne!(app.tools, tools);
    assert!(rx.try_recv().is_err());
    app.update(Update::TrustAnswered(id));
    assert!(!app.trust_open());
    assert_eq!(app.editor.text(), "my draft");
}

#[test]
fn trust_opens_the_dialog_on_the_saved_decision() {
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(8);
    app.editor.set_text("/trust").unwrap();
    press(&mut app, KeyCode::Enter, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::OpenTrust(session_id)) if session_id == id));
    assert!(!app.trust_open());

    let mut inherited = changed_view(id);
    inherited.saved = Some(SavedTrustDecision {
        path: "/work".into(),
        trusted: true,
        inherited: true,
    });
    app.update(Update::TrustDialog {
        view: Box::new(inherited),
        status: None,
    });
    assert_eq!(
        text(&app.trust_rows(80).unwrap()),
        [
            rule(80).as_str(),
            "",
            " Project trust",
            " /work/foo",
            "",
            " Saved decision: trusted (inherited from /work)",
            " Current session: trusted",
            " Pending review: 1 new or changed resource",
            " new      MCP server notes: ./server.sh --stdio",
            "",
            "     Trust",
            " → ✓ Trust parent folder (/work)",
            "     Do not trust",
            "",
            " ↑↓ navigate  enter save  escape/ctrl+c cancel",
            "",
            rule(80).as_str(),
        ]
    );
    assert_eq!(
        text(&app.trust_rows(40).unwrap())[4..9],
        [
            "",
            " Saved decision: trusted (inherited",
            " from /work)",
            " Current session: trusted",
            " Pending review: 1 new or changed",
        ]
    );
    // Escape closes it with no status.
    press(&mut app, KeyCode::Esc, &tx);
    assert!(!app.trust_open());
    assert_eq!(app.status, "");
    assert!(rx.try_recv().is_err());

    // A saved decision for the folder itself; nothing pending.
    let mut saved = view(id);
    saved.saved = Some(SavedTrustDecision {
        path: "/work/foo".into(),
        trusted: false,
        inherited: false,
    });
    saved.prompt = None;
    saved.resources.truncate(1);
    saved.resources[0].state = ResourceTrustState::Disabled;
    app.update(Update::TrustDialog {
        view: Box::new(saved),
        status: None,
    });
    let rows = text(&app.trust_rows(80).unwrap());
    assert_eq!(
        rows[5..12],
        [
            " Saved decision: untrusted (/work/foo)",
            " Current session: untrusted",
            "",
            "     Trust",
            "     Trust parent folder (/work)",
            " → ✓ Do not trust",
            "",
        ]
    );
    press(&mut app, KeyCode::Up, &tx);
    press(&mut app, KeyCode::Up, &tx);
    press(&mut app, KeyCode::Enter, &tx);
    assert!(!app.trust_open());
    assert_eq!(
        choice(rx.try_recv().unwrap()),
        Choice {
            session_id: id,
            choice: ProjectTrustChoice::Trust,
            root: "/work/foo".into(),
            digest: "sha256:one".into(),
        }
    );
    app.update(Update::TrustSaved {
        session_id: id,
        trusted: true,
    });
    assert_eq!(app.status, "Saved trust decision: trusted.");
    app.update(Update::TrustSaved {
        session_id: id,
        trusted: false,
    });
    assert_eq!(app.status, "Saved trust decision: untrusted.");

    // With no saved decision the selection starts on Trust.
    app.update(Update::TrustDialog {
        view: Box::new(view(id)),
        status: None,
    });
    assert_eq!(
        text(&app.trust_rows(80).unwrap())[5..12],
        [
            " Saved decision: none",
            " Current session: untrusted",
            " Pending review: 2 new or changed resources",
            " new      MCP server notes: ./server.sh --stdio",
            " changed  extension lint: .quip/extensions/lint",
            "",
            " →   Trust",
        ]
    );
}

#[test]
fn trust_says_why_it_has_no_dialog() {
    let (tx, mut rx) = mpsc::channel(8);
    let mut app = App::default();
    assert!(!app.open_trust(&tx));
    assert_eq!(app.status, "Open a chat before using /trust.");

    let mut app = attached();
    if let Some(session) = app.session.as_mut() {
        session.root_id = SessionId::new();
    }
    app.editor.set_text("/trust").unwrap();
    press(&mut app, KeyCode::Enter, &tx);
    assert_eq!(
        app.status,
        "Child agents use the root chat's project trust."
    );
    assert!(rx.try_recv().is_err());
    assert!(!app.trust_open());

    // A dialog read for a chat no longer shown is not opened.
    let mut app = attached();
    app.update(Update::TrustDialog {
        view: Box::new(view(SessionId::new())),
        status: None,
    });
    assert!(!app.trust_open());
}

#[test]
fn trust_closes_with_a_chat_deleted_elsewhere_and_never_answers_behind_the_picker() {
    let (tx, mut rx) = mpsc::channel(8);
    let row = |session: &quip_types::Session| crate::network::PickerRow {
        ephemeral: false,
        shell: None,
        session: session.clone(),
        run: None,
        goal: None,
        first_prompt: None,
        message_count: 1,
        coordination: Default::default(),
    };

    // Another client deletes the chat while `/trust` is open: the dialog
    // closes with the chat, and the picker takes the keys, so Enter
    // attaches the chat it selects.
    let mut app = attached();
    // The picker lists the chats of the folder the client started in.
    app.launch_cwd = "/project with spaces".into();
    app.trust_after_update(&tx);
    let session = app.session.clone().unwrap();
    let other = attached().session.unwrap();
    app.update(Update::TrustDialog {
        view: Box::new(view(session.id)),
        status: None,
    });
    app.trust_after_update(&tx);
    assert!(app.trust_open());
    let mut archived = session.clone();
    archived.archived = true;
    app.update(Update::Session(archived));
    app.trust_after_update(&tx);
    assert!(app.trust.dialog.is_none());
    app.update(Update::Picker(vec![row(&other)]));
    app.trust_after_update(&tx);
    assert!(!app.trust_open());
    assert_eq!(app.status, "This chat was deleted in another client.");
    press(&mut app, KeyCode::Enter, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Attach(id)) if id == other.id));
    assert!(rx.try_recv().is_err());

    // A dialog the picker draws over takes no keys and no paste.
    let mut app = attached();
    // The picker lists the chats of the folder the client started in.
    app.launch_cwd = "/project with spaces".into();
    let session = app.session.clone().unwrap();
    app.update(Update::TrustDialog {
        view: Box::new(view(session.id)),
        status: None,
    });
    app.update(Update::Picker(vec![row(&other)]));
    assert!(!app.trust_open());
    assert!(
        !text(&app.inline_document(80, 40))
            .iter()
            .any(|row| row.contains("Project trust"))
    );
    app.event(crossterm::event::Event::Paste("abc".into()), &tx);
    assert_eq!(app.editor.text(), "abc");
    for _ in 0..3 {
        press(&mut app, KeyCode::Backspace, &tx);
    }
    press(&mut app, KeyCode::Enter, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Attach(id)) if id == other.id));
    assert!(rx.try_recv().is_err());
}

/// `app`'s chat, or another, shown again as the worker shows it.
fn show(app: &mut App, other: &App) {
    let session = other.session.clone().unwrap();
    let branch = other.branch.clone().unwrap();
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(session),
        branch,
        nodes: Vec::new(),
        run: None,
        summaries: Vec::new(),
        names: Default::default(),
    });
}

#[test]
fn another_chat_shown_closes_trust_and_forgets_the_last_chats_lines() {
    let (tx, mut rx) = mpsc::channel(8);
    let mut app = attached();
    app.trust_after_update(&tx);
    let id = app.session.as_ref().unwrap().id;
    let mut saved = changed_view(id);
    saved.prompt = None;
    app.update(Update::Trust {
        view: Box::new(saved.clone()),
        read: Read::Saved,
    });
    app.trust_after_update(&tx);
    app.update(Update::TrustDialog {
        view: Box::new(saved),
        status: None,
    });
    app.trust_after_update(&tx);
    assert!(app.trust_open());
    assert!(!app.trust_lines().is_empty());

    // The same chat shown again, as after a branch summary: `/trust` stays
    // on the folder it read.
    let same = App {
        session: app.session.clone(),
        branch: app.branch.clone(),
        ..App::default()
    };
    show(&mut app, &same);
    app.trust_after_update(&tx);
    assert!(app.trust_open());

    // Another chat: `/trust` closes, and its lines are the other chat's.
    show(&mut app, &attached());
    app.trust_after_update(&tx);
    assert!(!app.trust_open());
    assert!(app.trust_lines().is_empty());
    press(&mut app, KeyCode::Enter, &tx);
    assert!(!matches!(rx.try_recv(), Ok(Action::TrustChoice(_))));
}

/// The transcript's rows, after the startup header.
fn transcript(app: &mut App) -> Vec<String> {
    let rows = text(&app.inline_document(100, 40));
    let start = rows
        .iter()
        .position(|row| row.contains("Ask it how to use or"))
        .expect("the startup header");
    rows[start + 1..]
        .iter()
        .take_while(|row| !row.starts_with('─'))
        .cloned()
        .collect()
}

/// The rows `update` adds to the document.
fn added(app: &mut App, update: Update) -> Vec<String> {
    let before = text(&app.inline_document(100, 60));
    app.update(update);
    let after = text(&app.inline_document(100, 60));
    let first = before
        .iter()
        .zip(&after)
        .position(|(before, after)| before != after)
        .unwrap_or(before.len());
    after[first..first + after.len().saturating_sub(before.len())].to_vec()
}

#[test]
fn a_shown_chat_warns_once_about_resources_that_do_not_start() {
    let untrusted = |id| {
        let mut view = view(id);
        view.prompt = None;
        view
    };
    // An empty chat gets the line with no blank row before it. The listing
    // already names the resources.
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    app.update(Update::Trust {
        view: Box::new(untrusted(id)),
        read: Read::Saved,
    });
    assert_eq!(
        added(
            &mut app,
            Update::Trust {
                view: Box::new(untrusted(id)),
                read: Read::Attached,
            },
        ),
        [
            " This project is not trusted. Project MCP servers and extensions are ignored. Use /trust to save a",
            " trust decision.",
        ]
    );

    // Only invalid resources: nothing that trust would start, no line.
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let mut invalid = untrusted(id);
    invalid.resources.drain(..2);
    app.update(Update::Trust {
        view: Box::new(invalid.clone()),
        read: Read::Saved,
    });
    assert!(
        added(
            &mut app,
            Update::Trust {
                view: Box::new(invalid),
                read: Read::Attached,
            },
        )
        .is_empty()
    );

    // A chat with content gets a blank row before the line.
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(8);
    // As the client does after each update.
    app.trust_after_update(&tx);
    let id = app.session.as_ref().unwrap().id;
    app.transcript.add_notice("Earlier output".into(), true);
    let mut trusted = changed_view(id);
    trusted.prompt = None;
    app.update(Update::Trust {
        view: Box::new(trusted.clone()),
        read: Read::Saved,
    });
    assert_eq!(
        added(
            &mut app,
            Update::Trust {
                view: Box::new(trusted.clone()),
                read: Read::Attached,
            },
        )
        .len(),
        3
    );
    let rows = transcript(&mut app);
    let line = rows
        .iter()
        .position(|row| row.contains("Project resources changed since"))
        .unwrap();
    assert_eq!(
        rows[line - 2..line + 2],
        [
            " Earlier output",
            "",
            " Project resources changed since they were trusted. New or changed MCP servers and extensions are",
            " ignored. Use /trust to review them.",
        ]
    );
    let count = |app: &mut App| {
        transcript(app)
            .iter()
            .filter(|row| row.contains("Project resources changed since"))
            .count()
    };
    assert_eq!(count(&mut app), 1);

    // A run that ends reads the folder again; the line is added once for
    // each set of resources.
    let mut running: Run = running(&app);
    app.update(Update::Run(Some(running.clone())));
    app.trust_after_update(&tx);
    assert!(rx.try_recv().is_err());
    running.state = RunState::Completed;
    app.update(Update::Run(Some(running)));
    app.trust_after_update(&tx);
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::ReadTrust { session_id, read: Read::RunEnded }) if session_id == id
    ));
    app.update(Update::Trust {
        view: Box::new(trusted.clone()),
        read: Read::RunEnded,
    });
    assert_eq!(count(&mut app), 1, "the same resources warned again");
    let mut more = trusted.clone();
    more.manifest_digest = "sha256:three".into();
    app.update(Update::Trust {
        view: Box::new(more.clone()),
        read: Read::RunEnded,
    });
    assert_eq!(count(&mut app), 2);
    app.update(Update::Trust {
        view: Box::new(more),
        read: Read::RunEnded,
    });
    assert_eq!(count(&mut app), 2);
    // After a run the untrusted line is not repeated.
    let mut untrusted = untrusted(id);
    untrusted.manifest_digest = "sha256:four".into();
    app.update(Update::Trust {
        view: Box::new(untrusted),
        read: Read::RunEnded,
    });
    assert!(
        !transcript(&mut app)
            .iter()
            .any(|row| row.contains("This project is not trusted."))
    );
    // A read for another chat changes nothing.
    let mut other = trusted;
    other.session_id = SessionId::new();
    other.manifest_digest = "sha256:five".into();
    app.update(Update::Trust {
        view: Box::new(other),
        read: Read::RunEnded,
    });
    assert_eq!(count(&mut app), 2);
    // No run, no read.
    app.trust_after_update(&tx);
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_reload_reads_trust_for_the_chat_still_shown() {
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(1);
    app.trust_reloaded(id);
    // A full queue keeps the read for the next update.
    tx.try_send(Action::Picker).unwrap();
    app.send_trust_reads(&tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Picker)));
    app.send_trust_reads(&tx);
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::ReadTrust { session_id, read: Read::Reloaded }) if session_id == id
    ));
    app.send_trust_reads(&tx);
    assert!(rx.try_recv().is_err());
    // A read for a chat no longer shown is dropped.
    app.trust_reloaded(SessionId::new());
    app.send_trust_reads(&tx);
    assert!(rx.try_recv().is_err());
}

/// A new `default_project_trust` saved from `/settings` reads the chat's
/// trust again, quietly. A full queue keeps the read for the next update,
/// apart from a read that a run or `/reload` owes, before or after the save,
/// since only the fallback's read reads the chat's inventory and extension
/// commands again. Without a chat nothing is read.
#[test]
fn a_saved_trust_fallback_reads_the_chats_trust_again() {
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(1);
    let sent = |rx: &mut mpsc::Receiver<Action>| match rx.try_recv() {
        Ok(Action::ReadTrust { session_id, read }) if session_id == id => Some(read),
        _ => None,
    };
    app.trust_policy_saved(&tx);
    assert_eq!(sent(&mut rx), Some(Read::Fallback));
    tx.try_send(Action::Picker).unwrap();
    app.trust_policy_saved(&tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Picker)));
    app.send_trust_reads(&tx);
    assert_eq!(sent(&mut rx), Some(Read::Fallback));
    app.send_trust_reads(&tx);
    assert!(rx.try_recv().is_err());

    let mut run = running(&app);
    for saved_first in [false, true] {
        tx.try_send(Action::Picker).unwrap();
        if saved_first {
            app.trust_policy_saved(&tx);
        }
        // A run of the chat ends.
        run.state = RunState::Running;
        app.update(Update::Run(Some(run.clone())));
        app.trust_after_update(&tx);
        run.state = RunState::Completed;
        app.update(Update::Run(Some(run.clone())));
        app.trust_after_update(&tx);
        if !saved_first {
            app.trust_policy_saved(&tx);
        }
        assert!(matches!(rx.try_recv(), Ok(Action::Picker)));
        app.send_trust_reads(&tx);
        assert_eq!(sent(&mut rx), Some(Read::Fallback));
        app.send_trust_reads(&tx);
        assert_eq!(sent(&mut rx), Some(Read::RunEnded));
        app.send_trust_reads(&tx);
        assert!(rx.try_recv().is_err());
    }
    tx.try_send(Action::Picker).unwrap();
    app.trust_reloaded(id);
    app.trust_policy_saved(&tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Picker)));
    app.send_trust_reads(&tx);
    assert_eq!(sent(&mut rx), Some(Read::Fallback));
    app.send_trust_reads(&tx);
    assert_eq!(sent(&mut rx), Some(Read::Reloaded));
    app.send_trust_reads(&tx);
    assert!(rx.try_recv().is_err());

    // A read owed to a chat no longer shown is dropped.
    tx.try_send(Action::Picker).unwrap();
    app.trust_policy_saved(&tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Picker)));
    let shown = app.session.take();
    app.send_trust_reads(&tx);
    app.session = shown;
    app.send_trust_reads(&tx);
    assert!(rx.try_recv().is_err());
    app.session = None;
    app.trust_policy_saved(&tx);
    assert!(rx.try_recv().is_err());
}

/// A new fallback that stops resources the chat had started adds the
/// warning line an attach shows, since no question asks about them in a
/// chat. A fallback that starts resources, or keeps stopped ones stopped,
/// adds nothing, and a run that ends after it does not repeat the line.
#[test]
fn a_saved_trust_fallback_that_stops_started_resources_warns() {
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(8);
    app.trust_after_update(&tx);
    let mut save = |app: &mut App| {
        app.trust_policy_saved(&tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::ReadTrust { session_id, read: Read::Fallback }) if session_id == id
        ));
    };
    let read = |app: &mut App, view: &ProjectTrustView, read: Read| {
        app.update(Update::Trust {
            view: Box::new(view.clone()),
            read,
        });
    };
    // The warning lines in the transcript, each as one string.
    let warnings = |app: &mut App| -> Vec<String> {
        transcript(app)
            .join("\n")
            .split("\n\n")
            .map(|line| line.trim().replace("\n ", " "))
            .filter(|line| [UNTRUSTED, CHANGED].contains(&line.as_str()))
            .collect()
    };
    // Nothing decides the folder, so `always` starts its valid resources.
    let mut always = view(id);
    always.policy = DefaultProjectTrust::Always;
    always.prompt = None;
    for resource in &mut always.resources[..2] {
        resource.admitted = true;
    }
    let mut never = view(id);
    never.policy = DefaultProjectTrust::Never;
    never.prompt = None;
    read(&mut app, &always, Read::Attached);
    assert!(warnings(&mut app).is_empty());
    save(&mut app);
    read(&mut app, &view(id), Read::Fallback);
    assert_eq!(warnings(&mut app), [UNTRUSTED]);
    save(&mut app);
    read(&mut app, &never, Read::Fallback);
    // A read the save did not ask for warns of nothing.
    read(&mut app, &always, Read::Fallback);
    read(&mut app, &never, Read::Fallback);
    assert_eq!(warnings(&mut app), [UNTRUSTED]);
    save(&mut app);
    read(&mut app, &always, Read::Fallback);
    assert_eq!(warnings(&mut app), [UNTRUSTED]);

    // A trusted folder whose new server `always` started.
    let mut trusted = changed_view(id);
    trusted.policy = DefaultProjectTrust::Always;
    trusted.prompt = None;
    trusted.resources[0].admitted = true;
    read(&mut app, &trusted, Read::Saved);
    save(&mut app);
    read(&mut app, &changed_view(id), Read::Fallback);
    assert_eq!(warnings(&mut app), [UNTRUSTED, CHANGED]);
    read(&mut app, &changed_view(id), Read::RunEnded);
    assert_eq!(warnings(&mut app), [UNTRUSTED, CHANGED]);
    // A read for another chat warns of nothing in this one.
    read(&mut app, &trusted, Read::Saved);
    save(&mut app);
    let mut other = view(SessionId::new());
    other.prompt = None;
    read(&mut app, &other, Read::Fallback);
    assert_eq!(warnings(&mut app), [UNTRUSTED, CHANGED]);
}

#[test]
fn the_listing_names_project_resources_that_do_not_start() {
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    assert!(app.trust_lines().is_empty());
    let mut view = changed_view(id);
    view.diagnostics = vec![".quip/mcp.json: server \"old\" has no command".into()];
    view.store_problem = Some("saved trust decisions cannot be read: fixture".into());
    app.update(Update::Trust {
        view: Box::new(view),
        read: Read::Saved,
    });
    assert_eq!(
        app.trust_lines(),
        [
            ".quip/mcp.json notes: ignored until trusted (/trust)",
            ".quip/mcp.json docs: define authenticated servers in ~/.quip/settings.toml",
            ".quip/mcp.json: server \"old\" has no command",
            "saved trust decisions cannot be read: fixture",
        ]
    );
    // The collapsed listing counts the server that waits for review, by
    // kind, and the invalid server, the scan diagnostic and the store
    // problem as trust problems; `lint` starts.
    let listing = app.trust_listing();
    assert_eq!(listing.lines, app.trust_lines());
    assert_eq!(listing.ignored, [("MCP server", 1)]);
    assert_eq!(listing.problems, 3);
    let rows = text(&app.inline_document(100, 60));
    assert!(
        rows.iter().any(|row| row
            == " Project resources ignored until trusted: 1 MCP server (/trust) · 3 project trust \
                problems"),
        "{rows:#?}"
    );
    assert!(
        !rows
            .iter()
            .any(|row| row.contains("[Resource diagnostics]"))
    );
    // A saved decision's read adds no warning line.
    assert!(
        !transcript(&mut app)
            .iter()
            .any(|row| row.contains("Project resources changed"))
    );
    // Ctrl+O shows them under its diagnostics.
    app.toggle_tool_output();
    let rows = text(&app.inline_document(100, 60));
    let heading = rows
        .iter()
        .position(|row| row.contains("[Resource diagnostics]"))
        .unwrap_or_else(|| panic!("{rows:#?}"));
    assert!(
        rows[heading..]
            .iter()
            .any(|row| row.contains(".quip/mcp.json notes: ignored until trusted (/trust)")),
        "{rows:#?}"
    );
}

/// A folder with more project resources than one trust view holds: the
/// row's counts cover only the listed ones, so it says how many more there
/// are, and Ctrl+O names the command that lists them all. When every listed
/// resource starts, the ones left out add nothing.
#[test]
fn the_listing_says_how_many_project_resources_the_trust_view_left_out() {
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let mut view = changed_view(id);
    view.omitted_resources = 3;
    app.update(Update::Trust {
        view: Box::new(view.clone()),
        read: Read::Saved,
    });
    assert_eq!(
        app.trust_lines(),
        [
            ".quip/mcp.json notes: ignored until trusted (/trust)",
            ".quip/mcp.json docs: define authenticated servers in ~/.quip/settings.toml",
            "3 more project resources not listed; quip trust status lists them all",
        ]
    );
    let listing = app.trust_listing();
    assert_eq!(listing.ignored, [("MCP server", 1)]);
    assert_eq!(listing.problems, 1);
    assert_eq!(listing.omitted, 3);
    let rows = text(&app.inline_document(140, 60));
    assert!(
        rows.iter().any(|row| row
            == " Project resources ignored until trusted: 1 MCP server (/trust) · 1 project trust \
                problem · 3 more project resources not listed"),
        "{rows:#?}"
    );

    // Only a scan diagnostic to show, and one resource left out.
    view.resources.retain(|resource| resource.admitted);
    view.omitted_resources = 1;
    view.diagnostics = vec![".quip/mcp.json: server \"old\" has no command".into()];
    app.update(Update::Trust {
        view: Box::new(view.clone()),
        read: Read::Saved,
    });
    assert_eq!(
        app.trust_lines(),
        [
            "1 more project resource not listed; quip trust status lists them all",
            ".quip/mcp.json: server \"old\" has no command",
        ]
    );
    let rows = text(&app.inline_document(140, 60));
    assert!(
        rows.iter().any(|row| row
            == " 1 project trust problem · 1 more project resource not listed · ctrl+o for \
                details"),
        "{rows:#?}"
    );

    // Everything listed starts: no line and no row.
    view.diagnostics.clear();
    app.update(Update::Trust {
        view: Box::new(view),
        read: Read::Saved,
    });
    assert!(app.trust_lines().is_empty());
    assert_eq!(app.trust_listing().omitted, 1);
    let rows = text(&app.inline_document(140, 60));
    assert!(
        !rows.iter().any(|row| row.contains("not listed")),
        "{rows:#?}"
    );
}
