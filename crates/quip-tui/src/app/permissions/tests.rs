use super::super::tests::{attached, key, model_state, running};
use super::*;
use crate::{network::Update, settings::Source};
use quip_runtime::RuntimePaths;
use quip_types::{
    ChatModelState, ExtensionCommandInfo, ExtensionCommandList, ReasoningLevel, SessionId,
};
use std::time::Duration;

struct Delay {
    started: oneshot::Sender<AgentPermissions>,
    finish: oneshot::Receiver<Result<(), String>>,
}

/// Saved settings whose agent permissions `/permissions` reads and writes.
#[derive(Default)]
pub(in crate::app) struct Host {
    delay: Mutex<Option<Delay>>,
    pub(in crate::app) saved: Mutex<Option<AgentPermissions>>,
    pub(in crate::app) writes: Mutex<Vec<AgentPermissions>>,
    pub(in crate::app) refusal: Mutex<Option<String>>,
    /// What keeps the saved file from applying as it says.
    pub(in crate::app) problem: Mutex<Option<PermissionsProblem>>,
}

impl Host {
    pub(in crate::app) fn new(saved: AgentPermissions) -> Arc<Self> {
        Arc::new(Self {
            saved: Mutex::new(Some(saved)),
            ..Self::default()
        })
    }
}

impl Source for Host {
    fn open(&self, _paths: &RuntimePaths) -> Result<crate::settings::Snapshot, String> {
        Err("unused".into())
    }

    fn agent_permissions(&self, _paths: &RuntimePaths) -> Option<AgentPermissions> {
        *self.saved.lock().unwrap()
    }

    fn agent_permissions_problem(&self, _paths: &RuntimePaths) -> Option<PermissionsProblem> {
        self.problem.lock().unwrap().clone()
    }

    fn set_agent_permissions(
        &self,
        _paths: &RuntimePaths,
        permissions: AgentPermissions,
    ) -> Result<PermissionsSaved, String> {
        let delay = self.delay.lock().unwrap().take();
        if let Some(delay) = delay {
            delay.started.send(permissions).unwrap();
            delay.finish.blocking_recv().unwrap()?;
        }
        if let Some(refusal) = self.refusal.lock().unwrap().clone() {
            return Err(refusal);
        }
        let previous = self.saved.lock().unwrap().replace(permissions);
        self.writes.lock().unwrap().push(permissions);
        Ok(PermissionsSaved {
            previous,
            changed: previous != Some(permissions),
            problem: self.problem.lock().unwrap().clone(),
        })
    }
}

/// Hold the first grant inside the blocking writer, after it chose its
/// preset but before the settings change.
async fn delay_grant(
    host: &Host,
    app: &mut App,
    actions: &mpsc::Sender<Action>,
) -> oneshot::Sender<Result<(), String>> {
    let (started, start) = oneshot::channel();
    let (release, finish) = oneshot::channel();
    *host.delay.lock().unwrap() = Some(Delay { started, finish });
    app.command("/permissions full", actions);
    let first = tokio::time::timeout(Duration::from_secs(5), start)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first, AgentPermissions::FULL);
    release
}

/// A chat attached while `host` holds its settings.
pub(in crate::app) fn with_host(host: &Arc<Host>) -> App {
    let mut app = attached();
    app.paths = Some(RuntimePaths::new("/sessions", "/config").unwrap());
    app.settings_source = Some(host.clone());
    reattach(&mut app);
    app
}

/// Opens the chat again, as the worker does after a reconnect.
pub(in crate::app) fn reattach(app: &mut App) {
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(app.session.clone().unwrap()),
        branch: app.branch.clone().unwrap(),
        nodes: Vec::new(),
        run: None,
        summaries: Vec::new(),
        names: Default::default(),
    });
}

/// Waits for the write in flight to report, as the draw tick polls it.
pub(in crate::app) async fn settle(app: &mut App, actions: &mpsc::Sender<Action>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while app.permissions_pending() {
            app.poll_settings(actions);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the permission write reports");
}

fn text(rows: &[Line<'static>]) -> Vec<String> {
    rows.iter().map(ToString::to_string).collect()
}

fn press(app: &mut App, code: KeyCode, actions: &mpsc::Sender<Action>) {
    assert!(!app.key(key(code, KeyModifiers::NONE), actions));
}

#[test]
fn a_rebound_selector_cannot_write_permissions_on_the_old_keys() {
    let host = Host::new(AgentPermissions::FULL);
    let mut app = with_host(&host);
    app.set_keymap(Keymap::test_bindings(&[
        (TuiSelectDown, "f1"),
        (TuiSelectConfirm, "f2"),
        (TuiSelectCancel, "f3"),
    ]));
    let (actions, _) = mpsc::channel(4);
    app.command("/permissions", &actions);
    let initial = app.permissions.selector.as_ref().unwrap().selected;
    for code in [KeyCode::Enter, KeyCode::Down, KeyCode::Esc] {
        press(&mut app, code, &actions);
        assert_eq!(app.permissions.selector.as_ref().unwrap().selected, initial);
    }
    press(&mut app, KeyCode::F(1), &actions);
    assert_ne!(app.permissions.selector.as_ref().unwrap().selected, initial);
    press(&mut app, KeyCode::F(3), &actions);
    assert!(app.permissions.selector.is_none());
    assert!(host.writes.lock().unwrap().is_empty());
}

/// T25: the selector draws the thinking selector's rows, with its own
/// title, context, items and check mark on the saved value.
#[test]
fn the_selector_follows_the_thinking_selector_rows() {
    let host = Host::new(AgentPermissions::FULL);
    let mut app = with_host(&host);
    let (actions, _messages) = mpsc::channel(4);
    // Three thinking levels, so both lists have three rows.
    let mut state: ChatModelState = model_state(&app);
    state.models[0].thinking_levels = vec![
        ReasoningLevel::Off,
        ReasoningLevel::Low,
        ReasoningLevel::High,
    ];
    app.update(Update::ChatModels {
        session_id: state.session_id,
        state: Some(Box::new(state)),
        change: None,
        error: None,
    });
    app.command("/thinking", &actions);
    let (thinking, thinking_cursor) = app.model_rows(100, 30).unwrap();
    // In unit tests the model controls draw each palette role in a color of
    // its own, so the thinking selector's styles are read back as the roles.
    let as_palette = |style: ratatui::style::Style| {
        ["accent", "muted", "dim", "text"]
            .into_iter()
            .find(|name| super::super::models::tests::role(name) == style)
            .map_or(style, crate::palette::role)
    };
    let thinking: Vec<Line<'static>> = thinking
        .into_iter()
        .map(|mut line| {
            line.style = as_palette(line.style);
            for span in &mut line.spans {
                span.style = as_palette(span.style);
            }
            line
        })
        .collect();
    press(&mut app, KeyCode::Esc, &actions);
    assert!(app.models.modal.is_none());

    app.command("/permissions", &actions);
    let (rows, cursor) = app.permission_rows(100, 30).unwrap();
    assert_eq!(
        text(&rows),
        [
            "",
            " Agent Permissions",
            " Changes apply at the next tool call, including in running chats",
            "> ",
            "",
            "→ ✓ full  Everything: files, shell, browser, sub-agents, MCP, extensions · default",
            "    no-shell  Files, browser and sub-agents; no shell, MCP or extensions",
            "    read-only  Read files, browser and sub-agents; no writes, shell, MCP or extensions",
            "",
            " ↑↓ navigate · enter select · escape cancel",
        ]
    );
    // The same rows, columns, styles and cursor as the thinking selector.
    assert_eq!(cursor, thinking_cursor);
    assert_eq!(rows.len(), thinking.len());
    let thinking_text = text(&thinking);
    assert_eq!(thinking_text[1], " Thinking Level");
    let last = rows.len() - 1;
    for index in [0, 3, 4, last - 1] {
        assert_eq!(text(&rows)[index], thinking_text[index], "row {index}");
    }
    // Rows, then the selected and an unselected item, styled alike.
    let styles = |line: &Line<'static>| {
        let spans: Vec<_> = line.spans.iter().map(|span| span.style).collect();
        (line.style, spans)
    };
    for index in [0, 1, 2, 3, 4, last - 1] {
        assert_eq!(
            styles(&rows[index]),
            styles(&thinking[index]),
            "row {index}"
        );
    }
    // The last row is each selector's hint. The thinking selector's is
    // the upstream one, which also names Ctrl+S to save the level as the default, in
    // the upstream dim color; this one keeps its own hint, whose text is checked
    // above, in the muted color of both selectors' context row.
    assert!(
        thinking_text[last].contains("to set as default"),
        "{}",
        thinking_text[last]
    );
    assert_eq!(styles(&rows[last]), styles(&rows[2]));
    assert_eq!(styles(&rows[last]), styles(&thinking[2]));
    let item = |rows: &[Line<'static>], selected: bool| {
        rows[5..rows.len() - 2]
            .iter()
            .find(|row| row.to_string().starts_with('→') == selected)
            .map(styles)
            .unwrap()
    };
    assert_eq!(item(&rows, true), item(&thinking, true));
    assert_eq!(item(&rows, false), item(&thinking, false));
    let marked = |rows: &[String]| rows.iter().any(|row| row.starts_with("→ ✓ "));
    assert!(marked(&text(&rows)));
    assert!(marked(&thinking_text));

    // It draws in the dock like the thinking selector.
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let screen = format!("{:?}", terminal.backend().buffer());
    assert!(screen.contains("Agent Permissions"), "{screen}");
    press(&mut app, KeyCode::Esc, &actions);
    assert!(app.permissions.selector.is_none());
    assert!(host.writes.lock().unwrap().is_empty());
}

/// The search ranks the rows as the slash menu ranks commands: each word,
/// or each part between slashes, must match, best first.
#[test]
fn the_search_ranks_rows_with_the_slash_menu_matcher() {
    let host = Host::new(AgentPermissions::FULL);
    let mut app = with_host(&host);
    let (actions, _messages) = mpsc::channel(4);
    app.command("/permissions", &actions);
    let labels = |app: &App| -> Vec<String> {
        let selector = app.permissions.selector.as_ref().unwrap();
        selector
            .items()
            .into_iter()
            .map(|item| item.label)
            .collect()
    };
    app.paste_permissions_search("read/shell");
    assert_eq!(labels(&app), ["read-only", "no-shell", "full"]);
}

/// T25: `/permissions full` writes at once and reports it like a thinking
/// level; `/permissions no-shell` adds what the narrowing means.
#[tokio::test]
async fn a_preset_argument_writes_without_the_selector_and_sets_the_status() {
    let host = Host::new(AgentPermissions::RESEARCH);
    let mut app = with_host(&host);
    // Keep room for each refresh. This status test has no network consumer.
    let (actions, _messages) = mpsc::channel(16);
    app.command("/permissions full", &actions);
    assert!(app.permissions.selector.is_none());
    assert_eq!(app.status, "Saving agent permissions...");
    settle(&mut app, &actions).await;
    assert_eq!(app.status, "Agent permissions: full");
    app.command("/permissions no-shell", &actions);
    settle(&mut app, &actions).await;
    assert_eq!(
        app.status,
        "Agent permissions: no-shell. Commands already running are not stopped. Goals that \
         change files need shell commands to verify them."
    );
    app.command("/permissions read-only", &actions);
    settle(&mut app, &actions).await;
    assert_eq!(
        app.status,
        "Agent permissions: read-only. Commands already running are not stopped."
    );
    // The same preset again reports it without the notes.
    app.command("/permissions read-only", &actions);
    settle(&mut app, &actions).await;
    assert_eq!(app.status, "Agent permissions: read-only");
    assert_eq!(
        *host.writes.lock().unwrap(),
        [
            AgentPermissions::FULL,
            AgentPermissions::NO_SHELL,
            AgentPermissions::RESEARCH,
            AgentPermissions::RESEARCH,
        ]
    );

    // While the file cannot be read whole, every change says what to fix,
    // even one the file already held. The daemon allows no more than the
    // last file it read whole, which this terminal cannot see, so a change
    // that narrows what the file held may still wait: no-shell after full.
    *host.problem.lock().unwrap() =
        Some(PermissionsProblem::Unread("misspelled is unknown".into()));
    let waiting = "Until settings.toml is fixed (misspelled is unknown; quip doctor shows where), \
                   Quip allows no more than the last valid file did.";
    for (preset, notes) in [
        ("full", waiting.to_owned()),
        ("full", waiting.to_owned()),
        (
            "no-shell",
            format!(
                "{waiting} Commands already running are not stopped. Goals that change files \
                 need shell commands to verify them."
            ),
        ),
        (
            "read-only",
            format!("{waiting} Commands already running are not stopped."),
        ),
    ] {
        app.command(&format!("/permissions {preset}"), &actions);
        settle(&mut app, &actions).await;
        assert_eq!(app.status, format!("Agent permissions: {preset}. {notes}"));
    }
    // While the daemon cannot read the agent settings, nothing applies.
    *host.problem.lock().unwrap() = Some(PermissionsProblem::Held(
        "agents.max_depth is invalid".into(),
    ));
    app.command("/permissions full", &actions);
    settle(&mut app, &actions).await;
    assert_eq!(
        app.status,
        "Agent permissions: full. Agent work waits until settings.toml is fixed \
         (agents.max_depth is invalid; quip doctor shows where)."
    );
    *host.problem.lock().unwrap() = None;

    // A refusal is the status line.
    *host.refusal.lock().unwrap() =
        Some("settings.toml has a syntax error; fix it first (quip doctor shows where).".into());
    app.command("/permissions full", &actions);
    settle(&mut app, &actions).await;
    assert_eq!(
        app.status,
        "settings.toml has a syntax error; fix it first (quip doctor shows where)."
    );
}

#[tokio::test]
async fn a_permission_save_keeps_first_and_anonymous_drafts_in_the_editor() {
    for text in ["first message", "/anon"] {
        let host = Host::new(AgentPermissions::FULL);
        let mut app = with_host(&host);
        let id = app.session.as_ref().unwrap().id;
        app.ephemeral = true;
        app.update(Update::Fresh {
            id,
            ready: true,
            moved_from: None,
        });
        let (tx, mut rx) = mpsc::channel(4);
        app.command("/permissions read-only", &tx);
        app.editor.set_text(text).unwrap();
        assert!(!app.submit(&tx, quip_types::QueuedInputKind::Steering));
        assert_eq!(app.editor.text(), text);
        assert!(!app.pending && !app.switching);
        assert!(rx.try_recv().is_err());
        settle(&mut app, &tx).await;
        assert_eq!(
            *host.saved.lock().unwrap(),
            Some(AgentPermissions::RESEARCH)
        );
        assert_eq!(app.editor.text(), text);
        while let Ok(action) = rx.try_recv() {
            assert!(matches!(action, Action::RefreshExtensionCommands(_)));
        }
        assert!(!app.submit(&tx, quip_types::QueuedInputKind::Steering));
        if text == "/anon" {
            assert!(matches!(rx.try_recv(), Ok(Action::Anonymous { .. })));
        } else {
            assert!(matches!(rx.try_recv(), Ok(Action::PrepareFirstTurn { .. })));
        }
    }
}

#[tokio::test]
async fn the_latest_preset_follows_a_delayed_grant_even_when_the_grant_fails() {
    for failed in [false, true] {
        let host = Host::new(AgentPermissions::NO_SHELL);
        let mut app = with_host(&host);
        let (actions, _messages) = mpsc::channel(4);
        let release = delay_grant(&host, &mut app, &actions).await;
        for preset in ["no-shell", "read-only"] {
            app.editor
                .set_text(&format!("/permissions {preset}"))
                .unwrap();
            assert!(!app.submit(&actions, quip_types::QueuedInputKind::Steering));
            assert!(app.editor.is_empty());
            assert!(app.status.contains(preset), "{}", app.status);
        }
        assert!(host.writes.lock().unwrap().is_empty());
        release
            .send(if failed {
                Err("grant failed".into())
            } else {
                Ok(())
            })
            .unwrap();
        settle(&mut app, &actions).await;
        let mut expected = Vec::new();
        if !failed {
            expected.push(AgentPermissions::FULL);
        }
        expected.push(AgentPermissions::RESEARCH);
        assert_eq!(*host.writes.lock().unwrap(), expected);
        assert_eq!(app.agent_permissions(), Some(AgentPermissions::RESEARCH));
        assert!(
            app.status.starts_with("Agent permissions: read-only"),
            "{}",
            app.status
        );
    }
}

#[tokio::test]
async fn a_revocation_from_the_selector_reaches_the_writer_without_another_draw() {
    let host = Host::new(AgentPermissions::RESEARCH);
    let mut app = with_host(&host);
    let (actions, _messages) = mpsc::channel(4);
    let release = delay_grant(&host, &mut app, &actions).await;
    app.command("/permissions", &actions);
    // Read-only is still marked while the grant waits. Confirming it must
    // still supersede the grant.
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.permissions.selector.is_none());
    assert!(app.status.contains("read-only"));
    drop(app);
    release.send(Ok(())).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while host.writes.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("both saves finish after the chat closes");
    assert_eq!(
        *host.saved.lock().unwrap(),
        Some(AgentPermissions::RESEARCH)
    );
}

#[tokio::test]
async fn a_finished_but_unpolled_grant_does_not_swallow_a_revocation() {
    let host = Host::new(AgentPermissions::RESEARCH);
    let mut app = with_host(&host);
    let (actions, _messages) = mpsc::channel(4);
    let (finished, result) = oneshot::channel();
    app.permissions.pending = Some(PendingSave {
        name: "full",
        next: Arc::new(Mutex::new(None)),
        result,
    });
    finished
        .send(host.set_agent_permissions(app.paths.as_ref().unwrap(), AgentPermissions::FULL))
        .unwrap();
    app.command("/permissions read-only", &actions);
    settle(&mut app, &actions).await;
    assert_eq!(
        *host.writes.lock().unwrap(),
        [AgentPermissions::FULL, AgentPermissions::RESEARCH]
    );
    assert!(app.status.starts_with("Agent permissions: read-only"));
}

/// T25: an unknown preset is named, and nothing is written; without the
/// settings host the command says settings are unavailable.
#[test]
fn an_unknown_preset_is_refused_without_a_write() {
    let host = Host::new(AgentPermissions::FULL);
    let mut app = with_host(&host);
    let (actions, _messages) = mpsc::channel(4);
    app.command("/permissions everything", &actions);
    assert_eq!(
        app.status,
        "Unknown permission preset \"everything\". Use full, no-shell or read-only."
    );
    assert!(!app.permissions_pending());
    assert!(app.permissions.selector.is_none());
    app.settings_source = None;
    app.command("/permissions", &actions);
    assert_eq!(app.status, "Global settings are unavailable.");
    assert!(app.permissions.selector.is_none());
    assert!(host.writes.lock().unwrap().is_empty());
}

/// T25: saved permissions that match no preset get a first `custom` row with
/// the check mark, which Enter leaves as it is; another row sets its preset.
#[tokio::test]
async fn a_custom_row_describes_saved_permissions_no_preset_has() {
    let custom = AgentPermissions {
        browser: false,
        ..AgentPermissions::RESEARCH
    };
    let host = Host::new(custom);
    let mut app = with_host(&host);
    let (actions, _messages) = mpsc::channel(4);
    app.command("/permissions", &actions);
    let rows = text(&app.permission_rows(100, 30).unwrap().0);
    assert_eq!(
        rows[5..9],
        [
            "→ ✓ custom  Read files and sub-agents; no writes, shell, browser, MCP or extensions",
            "    full  Everything: files, shell, browser, sub-agents, MCP, extensions · default",
            "    no-shell  Files, browser and sub-agents; no shell, MCP or extensions",
            "    read-only  Read files, browser and sub-agents; no writes, shell, MCP or extensions",
        ]
    );
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.permissions.selector.is_none());
    assert!(!app.permissions_pending());
    assert!(host.writes.lock().unwrap().is_empty());

    // Typing filters the rows; Enter sets the best match.
    app.command("/permissions", &actions);
    for character in "no-sh".chars() {
        press(&mut app, KeyCode::Char(character), &actions);
    }
    let rows = text(&app.permission_rows(100, 30).unwrap().0);
    assert_eq!(rows[3], "> no-sh");
    assert!(rows[5].starts_with("→   no-shell  "), "{rows:?}");
    press(&mut app, KeyCode::Enter, &actions);
    settle(&mut app, &actions).await;
    assert_eq!(*host.writes.lock().unwrap(), [AgentPermissions::NO_SHELL]);
    assert!(
        app.status.starts_with("Agent permissions: no-shell. "),
        "{}",
        app.status
    );

    // Unreadable settings mark no row; the cursor starts on the first.
    *host.saved.lock().unwrap() = None;
    app.command("/permissions", &actions);
    let rows = text(&app.permission_rows(100, 30).unwrap().0);
    assert!(rows[5].starts_with("→   full  "), "{rows:?}");
    assert!(!rows.iter().any(|row| row.contains('✓')), "{rows:?}");
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    settle(&mut app, &actions).await;
    assert_eq!(
        app.status,
        "Agent permissions: read-only. Commands already running are not stopped."
    );
}

fn hello() -> ExtensionCommandList {
    ExtensionCommandList {
        commands: vec![ExtensionCommandInfo {
            extension: "hello".into(),
            name: "hello".into(),
            description: "Greet someone".into(),
            argument_hint: None,
        }],
        diagnostics: Vec::new(),
    }
}

fn restricted() -> ExtensionCommandList {
    ExtensionCommandList {
        commands: Vec::new(),
        diagnostics: vec![
            "Extension hello: extensions require full agent permissions in settings".into(),
        ],
    }
}

fn refreshed(messages: &mut mpsc::Receiver<Action>) -> Option<SessionId> {
    std::iter::from_fn(|| messages.try_recv().ok()).find_map(|action| match action {
        Action::RefreshExtensionCommands(session_id) => Some(session_id),
        _ => None,
    })
}

#[test]
fn a_full_action_queue_retries_the_extension_refresh_without_another_settings_change() {
    let host = Host::new(AgentPermissions::RESEARCH);
    let mut app = with_host(&host);
    let id = app.session.as_ref().unwrap().id;
    let (actions, mut messages) = mpsc::channel(1);
    assert!(actions.try_send(Action::ReadChatModels(id)).is_ok());
    *host.saved.lock().unwrap() = Some(AgentPermissions::FULL);
    app.check_permissions();
    app.poll_permissions(&actions);
    assert!(app.permissions_pending());
    app.editor.set_text("/hello Ada").unwrap();
    assert!(!app.submit(&actions, quip_types::QueuedInputKind::Steering));
    assert!(app.status.starts_with("Agent permissions changed;"));
    assert_eq!(app.editor.text(), "/hello Ada");
    assert!(matches!(messages.try_recv(), Ok(Action::ReadChatModels(_))));
    app.poll_permissions(&actions);
    assert_eq!(refreshed(&mut messages), Some(id));
    assert!(!app.permissions_pending());
    app.poll_permissions(&actions);
    assert_eq!(refreshed(&mut messages), None);
    app.update(Update::ExtensionCommandsRefreshed {
        session_id: id,
        result: Ok(hello()),
    });
    assert!(app.extension_command("/hello Ada").is_some());
}

/// T26: a widening from `/permissions` lists the extension commands again,
/// and they run without `/reload`. The status keeps naming the change, and a
/// write that changes nothing lists nothing.
#[tokio::test]
async fn extension_commands_appear_after_a_widening_without_a_reload() {
    let host = Host::new(AgentPermissions::RESEARCH);
    let mut app = with_host(&host);
    let id = app.session.as_ref().unwrap().id;
    let (actions, mut messages) = mpsc::channel(8);
    app.update(Update::ExtensionCommands {
        session_id: id,
        result: Ok(restricted()),
    });
    assert!(app.extension_command("/hello Ada").is_none());

    app.command("/permissions full", &actions);
    settle(&mut app, &actions).await;
    assert_eq!(refreshed(&mut messages), Some(id));
    app.update(Update::ExtensionCommandsRefreshed {
        session_id: id,
        result: Ok(hello()),
    });
    assert_eq!(app.status, "Agent permissions: full");
    assert!(app.extension_issues.is_empty());
    assert_eq!(
        app.extension_command("/hello Ada"),
        Some(("hello".into(), "hello", "Ada"))
    );
    // Another chat's list and a list that could not be fetched change
    // nothing.
    for (session_id, result) in [
        (SessionId::new(), Ok(restricted())),
        (id, Err("connection refused".into())),
    ] {
        app.update(Update::ExtensionCommandsRefreshed { session_id, result });
        assert!(app.extension_command("/hello").is_some());
    }
    app.command("/permissions full", &actions);
    settle(&mut app, &actions).await;
    assert_eq!(refreshed(&mut messages), None);
}

/// T26: the saved permissions are checked when a run stops and after
/// `/settings` saves, since another terminal may have changed them; they are
/// listed again only when they differ from those the commands were listed
/// under.
#[tokio::test]
async fn a_change_from_another_terminal_is_listed_when_a_run_stops() {
    let host = Host::new(AgentPermissions::FULL);
    let mut app = with_host(&host);
    let id = app.session.as_ref().unwrap().id;
    let (actions, mut messages) = mpsc::channel(8);
    app.update(Update::ExtensionCommands {
        session_id: id,
        result: Ok(hello()),
    });
    let run = running(&app);
    app.update(Update::Run(Some(run.clone())));
    *host.saved.lock().unwrap() = Some(AgentPermissions::NO_SHELL);
    // Nothing is checked while the run goes on.
    app.update(Update::Run(Some(run.clone())));
    assert!(!app.permissions_pending());
    let status = app.status.clone();
    app.update(Update::Run(Some(Run {
        state: RunState::Completed,
        ..run.clone()
    })));
    settle(&mut app, &actions).await;
    assert_eq!(refreshed(&mut messages), Some(id));
    app.update(Update::ExtensionCommandsRefreshed {
        session_id: id,
        result: Ok(restricted()),
    });
    assert!(app.extension_command("/hello").is_none());
    assert_eq!(app.extension_issues, restricted().diagnostics);
    assert_eq!(app.status, status);

    // A run that stops without a change lists nothing.
    app.update(Update::Run(Some(run)));
    app.update(Update::Run(None));
    settle(&mut app, &actions).await;
    assert_eq!(refreshed(&mut messages), None);

    // A /settings save is checked the same way.
    *host.saved.lock().unwrap() = Some(AgentPermissions::FULL);
    app.check_permissions();
    settle(&mut app, &actions).await;
    assert_eq!(refreshed(&mut messages), Some(id));

    // Reopening the chat lists its commands under the saved permissions.
    *host.saved.lock().unwrap() = Some(AgentPermissions::RESEARCH);
    reattach(&mut app);
    app.check_permissions();
    settle(&mut app, &actions).await;
    assert_eq!(refreshed(&mut messages), None);
}

fn screen(app: &mut App) -> ratatui::buffer::Buffer {
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    terminal.backend().buffer().clone()
}

fn warnings(app: &mut App) -> Vec<Line<'static>> {
    app.transcript
        .rows(120)
        .iter()
        .filter(|line| line.to_string().contains("Warning:"))
        .cloned()
        .collect()
}

/// T27: a root chat opened while the permissions are restricted shows one
/// warning line. Under full permissions the screen is the one a client
/// without settings draws, the upstream startup capture.
#[test]
fn attaching_warns_once_only_while_restricted() {
    let mut app = attached();
    let plain = screen(&mut app);
    let host = Host::new(AgentPermissions::FULL);
    app.paths = Some(RuntimePaths::new("/sessions", "/config").unwrap());
    app.settings_source = Some(host.clone());
    reattach(&mut app);
    assert_eq!(screen(&mut app), plain);
    assert!(warnings(&mut app).is_empty());

    *host.saved.lock().unwrap() = Some(AgentPermissions::NO_SHELL);
    reattach(&mut app);
    // Opening the chat again replaces the line rather than adding another.
    reattach(&mut app);
    let lines = warnings(&mut app);
    assert_eq!(lines.len(), 1);
    assert_eq!(
        lines[0].to_string().trim(),
        "Warning: Agent permissions are restricted (no shell commands). Use /permissions to \
         change them."
    );
    assert!(
        lines[0]
            .spans
            .iter()
            .any(|span| span.style.fg == crate::palette::role("warning").fg),
        "{:?}",
        lines[0]
    );
    assert_ne!(screen(&mut app), plain);

    // Settings that cannot be read whole say what keeps the permissions
    // from applying as they are; with no reason given, nothing is shown.
    *host.saved.lock().unwrap() = None;
    reattach(&mut app);
    assert!(warnings(&mut app).is_empty());
    for (problem, warning) in [
        (
            PermissionsProblem::Unread("misspelled is unknown".into()),
            "Warning: Agent permissions may be restricted. Until settings.toml is fixed \
             (misspelled is unknown; quip doctor shows where), Quip allows no more than the last \
             valid file did.",
        ),
        (
            PermissionsProblem::Held("agents.max_depth is invalid".into()),
            "Warning: Agent work waits until settings.toml is fixed (agents.max_depth is \
             invalid; quip doctor shows where).",
        ),
    ] {
        *host.problem.lock().unwrap() = Some(problem);
        reattach(&mut app);
        let text: Vec<_> = app
            .transcript
            .rows(400)
            .iter()
            .map(ToString::to_string)
            .filter(|line| line.contains("Warning:"))
            .collect();
        assert_eq!(text.len(), 1, "{text:?}");
        assert_eq!(text[0].trim(), warning);
    }

    // Child chats show nothing.
    *host.saved.lock().unwrap() = Some(AgentPermissions::RESEARCH);
    app.session.as_mut().unwrap().parent_id = Some(SessionId::new());
    reattach(&mut app);
    assert!(warnings(&mut app).is_empty());
}

/// The warning goes once the permissions are full, set here or in another
/// terminal; a write that cannot apply as written keeps it.
#[tokio::test]
async fn the_warning_goes_once_the_permissions_are_full() {
    let host = Host::new(AgentPermissions::NO_SHELL);
    let mut app = with_host(&host);
    let (actions, _messages) = mpsc::channel(8);
    assert_eq!(warnings(&mut app).len(), 1);
    app.command("/permissions read-only", &actions);
    settle(&mut app, &actions).await;
    assert_eq!(warnings(&mut app).len(), 1);
    *host.problem.lock().unwrap() =
        Some(PermissionsProblem::Unread("misspelled is unknown".into()));
    app.command("/permissions full", &actions);
    settle(&mut app, &actions).await;
    assert_eq!(warnings(&mut app).len(), 1);
    *host.problem.lock().unwrap() = None;
    app.command("/permissions full", &actions);
    settle(&mut app, &actions).await;
    assert!(warnings(&mut app).is_empty());

    // Another terminal widening it is seen at the next check.
    *host.saved.lock().unwrap() = Some(AgentPermissions::RESEARCH);
    reattach(&mut app);
    assert_eq!(warnings(&mut app).len(), 1);
    *host.saved.lock().unwrap() = Some(AgentPermissions::FULL);
    app.check_permissions();
    settle(&mut app, &actions).await;
    assert!(warnings(&mut app).is_empty());
}

/// T26: a change from another terminal reaches an idle chat without a run
/// stopping. Typing a command the list does not have yet lists the
/// commands again and keeps the draft; a change to the settings file is
/// seen by its stamp.
#[tokio::test]
async fn an_idle_chat_lists_commands_again_after_a_change_elsewhere() {
    let host = Host::new(AgentPermissions::RESEARCH);
    let mut app = with_host(&host);
    let id = app.session.as_ref().unwrap().id;
    let (actions, mut messages) = mpsc::channel(8);
    app.update(Update::ExtensionCommands {
        session_id: id,
        result: Ok(restricted()),
    });
    // `quip settings permissions full` in a shell, with no run here.
    *host.saved.lock().unwrap() = Some(AgentPermissions::FULL);
    app.editor.set_text("/hello Ada").unwrap();
    assert!(!app.submit(&actions, quip_types::QueuedInputKind::Steering));
    assert_eq!(refreshed(&mut messages), Some(id));
    assert_eq!(
        app.status,
        "Agent permissions changed; listing extension commands again. Try /hello again in a \
         moment."
    );
    assert_eq!(app.editor.text(), "/hello Ada");
    // Until the list arrives, the command is not called unknown.
    assert!(!app.submit(&actions, quip_types::QueuedInputKind::Steering));
    assert!(
        app.status.starts_with("Agent permissions changed;"),
        "{}",
        app.status
    );
    assert_eq!(refreshed(&mut messages), None);
    app.update(Update::ExtensionCommandsRefreshed {
        session_id: id,
        result: Ok(hello()),
    });
    assert!(!app.submit(&actions, quip_types::QueuedInputKind::Steering));
    assert!(matches!(
        messages.try_recv(),
        Ok(Action::RunExtensionCommand(request)) if request.command == "hello"
    ));
    // A command no extension has is unknown, as before.
    app.update(Update::ExtensionCommand {
        session_id: id,
        command: "hello".into(),
        result: Err("done".into()),
    });
    app.editor.set_text("/nothing").unwrap();
    assert!(!app.submit(&actions, quip_types::QueuedInputKind::Steering));
    assert_eq!(app.status, "Unknown command /nothing. Type / for commands.");

    // The settings file's stamp: no change, no check; a save, one check.
    let root = tempfile::tempdir().unwrap();
    app.paths =
        Some(RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap());
    std::fs::create_dir_all(root.path().join("config")).unwrap();
    let file = root.path().join("config/settings.toml");
    std::fs::write(&file, "schema_version = 1\n").unwrap();
    reattach(&mut app);
    assert!(!app.watch_permissions());
    *host.saved.lock().unwrap() = Some(AgentPermissions::NO_SHELL);
    std::fs::write(&file, "schema_version = 1\n# saved elsewhere\n").unwrap();
    assert!(app.watch_permissions());
    settle(&mut app, &actions).await;
    assert_eq!(refreshed(&mut messages), Some(id));
    assert!(!app.watch_permissions());
    // Opening the `/` menu checks the stamp too.
    *host.saved.lock().unwrap() = Some(AgentPermissions::FULL);
    std::fs::remove_file(&file).unwrap();
    app.editor.set_text("").unwrap();
    press(&mut app, KeyCode::Char('/'), &actions);
    assert!(app.input.menu.open());
    assert!(app.permissions_pending());
    settle(&mut app, &actions).await;
    assert_eq!(refreshed(&mut messages), Some(id));
}

/// A permission revocation must reach the settings writer even while
/// the chat has both a command and a model preference waiting for replies.
#[tokio::test]
async fn revocation_does_not_wait_for_a_model_change_or_a_turn_receipt() {
    let host = Host::new(AgentPermissions::FULL);
    let mut app = with_host(&host);
    let run = running(&app);
    app.run = Some(run.clone());
    app.pending = true;
    let state = model_state(&app);
    super::super::tests::chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(8);
    app.editor.set_text("/effort low").unwrap();
    assert!(!app.submit(&actions, quip_types::QueuedInputKind::Steering));
    assert!(matches!(messages.try_recv(), Ok(Action::SetChatModels(_))));
    app.editor.set_text("/permissions read-only").unwrap();
    assert!(!app.submit(&actions, quip_types::QueuedInputKind::Steering));
    settle(&mut app, &actions).await;
    assert_eq!(*host.writes.lock().unwrap(), [AgentPermissions::RESEARCH]);
    assert!(app.pending && app.chat_change_pending());
    assert_eq!(app.run.as_ref().unwrap().lease(), run.lease());
}

/// `/permissions` writes the settings itself while the terminal waits for
/// a receipt from the daemon. Similar-looking names still wait.
#[tokio::test]
async fn permissions_work_while_a_receipt_is_pending() {
    let host = Host::new(AgentPermissions::RESEARCH);
    let mut app = with_host(&host);
    let (actions, _messages) = mpsc::channel(8);
    app.pending = true;
    app.editor.set_text(" /permissions full").unwrap();
    assert!(!app.submit(&actions, quip_types::QueuedInputKind::Steering));
    settle(&mut app, &actions).await;
    assert_eq!(app.status, "Agent permissions: full");
    assert!(app.editor.is_empty());
    assert_eq!(*host.writes.lock().unwrap(), [AgentPermissions::FULL]);
    app.editor.set_text("/permissions").unwrap();
    assert!(!app.submit(&actions, quip_types::QueuedInputKind::Steering));
    assert!(app.permissions.selector.is_some());
    press(&mut app, KeyCode::Esc, &actions);
    app.editor.set_text("/permissionsx").unwrap();
    assert!(!app.submit(&actions, quip_types::QueuedInputKind::Steering));
    assert_eq!(
        app.status,
        "Waiting for the command receipt; your draft is preserved."
    );
    assert!(app.pending);
}

#[test]
fn late_login_cannot_capture_the_permissions_selector() {
    let host = Host::new(AgentPermissions::FULL);
    let mut app = with_host(&host);
    let (actions, mut messages) = mpsc::channel(16);
    app.command("/login", &actions);
    assert!(matches!(messages.try_recv(), Ok(Action::ReadChatModels(_))));
    app.command("/permissions", &actions);
    assert!(app.permissions.selector.is_some());
    let state = model_state(&app);
    app.worker_update(
        Update::ChatModels {
            session_id: state.session_id,
            state: Some(Box::new(state)),
            change: None,
            error: None,
        },
        &actions,
    );
    assert!(app.login.dialog.is_none() && app.permissions.selector.is_some());
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    assert!(!app.dialog_open());
    assert!(host.writes.lock().unwrap().is_empty());
}
