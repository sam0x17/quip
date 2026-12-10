//! Expected screens come from Pi 1.8.0: its MCP manager menus
//! (`extensions/mcp/index.js` `serversMenu`, `serverMenu`, `showTools` and
//! `chooseExposure`) run with Node over the same servers and drawn by its
//! `McpManagerView`, with `settings.toml` in place of `mcp.json`. Trailing
//! spaces are trimmed.

use super::*;
use crate::{
    app::tests::{attached, key, running},
    network::Update,
    settings::{Snapshot, Source},
};
use crossterm::event::{Event, KeyCode, KeyModifiers, MouseEvent, MouseEventKind};
use quip_runtime::RuntimePaths;
use quip_types::{McpToolView, McpTransport, RunState};
use std::sync::Arc;

const PATH: &str = "/cfg/settings.toml";

fn server(name: &str, state: McpConnectionState) -> McpServerView {
    McpServerView {
        server: if name == "lightpanda" {
            McpServerRef::Lightpanda
        } else {
            McpServerRef::Configured(name.into())
        },
        name: name.into(),
        scope: McpServerScope::Global,
        source: PATH.into(),
        override_source: None,
        transport: Some(McpTransport::Stdio),
        target: format!("/opt/{name}"),
        enabled: state != McpConnectionState::Disabled,
        state,
        attempt: 1,
        tools: Vec::new(),
        tools_omitted: 0,
    }
}

fn view(session_id: SessionId) -> McpSessionView {
    let mut notes = server("notes", McpConnectionState::Connected);
    notes.target = "/opt/notes-server --stdio".into();
    notes.attempt = 2;
    notes.tools = vec![McpToolView {
        name: "write_note".into(),
        description: "Write a note".into(),
    }];
    let mut broken = server(
        "broken",
        McpConnectionState::Failed {
            error: "spawn /nope ENOENT\nmore detail".into(),
        },
    );
    broken.target = "/nope".into();
    broken.attempt = 3;
    let mut off = server("off", McpConnectionState::Disabled);
    off.transport = Some(McpTransport::StreamableHttp);
    off.target = "https://catalog.example/mcp?key=…".into();
    let mut lightpanda = server("lightpanda", McpConnectionState::Connecting);
    lightpanda.transport = None;
    lightpanda.target = "/opt/lightpanda mcp".into();
    McpSessionView {
        session_id,
        settings_path: PATH.into(),
        notices: Vec::new(),
        restriction: None,
        servers: vec![
            notes,
            broken,
            off,
            lightpanda,
            server("Zed_1", McpConnectionState::Disconnected),
            server("zed-2", McpConnectionState::Disconnected),
        ],
    }
}

fn panel(writable: bool) -> Panel {
    let id = SessionId::new();
    let mut panel = Panel::new(id, writable);
    panel.update(Ok(view(id)));
    panel
}

fn screen(panel: &Panel, width: u16) -> Vec<String> {
    panel
        .rows(width, usize::MAX)
        .iter()
        .map(|line| line.to_string().trim_end().to_owned())
        .collect()
}

fn press(panel: &mut Panel, code: KeyCode) -> Effect {
    panel.key(key(code, KeyModifiers::NONE))
}

fn rule(width: usize) -> String {
    "─".repeat(width)
}

/// Opens a server's menu from the list.
fn open(panel: &mut Panel, name: &str) {
    while panel.list.selected_item().unwrap().value != name {
        press(panel, KeyCode::Down);
    }
    assert_eq!(press(panel, KeyCode::Enter), Effect::Stay);
}

#[test]
fn the_server_list_sorts_and_describes_servers_like_pi() {
    let panel = panel(true);
    assert_eq!(
        screen(&panel, 100),
        [
            rule(100).as_str(),
            " MCP servers",
            "",
            "→ broken                          failed: spawn /nope ENOENT · direct · global",
            "  Zed_1                           disconnected · direct · global",
            "  zed-2                           disconnected · direct · global",
            "  lightpanda                      connecting… · direct · global",
            "  notes                           connected · 1 tool · direct · global",
            "  off                             disabled · direct · global",
            "",
            " enter manage • escape/ctrl+c close",
            rule(100).as_str(),
        ]
    );
    // Descriptions go at 40 columns, as in pi-tui.
    assert_eq!(
        screen(&panel, 40)[3..9],
        [
            "→ broken",
            "  Zed_1",
            "  zed-2",
            "  lightpanda",
            "  notes",
            "  off"
        ]
    );
}

#[test]
fn server_menus_offer_pi_items_for_each_state() {
    let mut panel = panel(true);
    open(&mut panel, "notes");
    assert_eq!(
        screen(&panel, 100),
        [
            rule(100).as_str(),
            " MCP server notes",
            " /opt/notes-server --stdio",
            " global: /cfg/settings.toml",
            " State: connected · 1 tool",
            "",
            "→ Tools                           1 offered",
            "  Reconnect",
            "  Exposure                        direct",
            "  Disable                         saved to the global settings.toml",
            "",
            " enter select • escape/ctrl+c back",
            rule(100).as_str(),
        ]
    );
    assert_eq!(
        screen(&panel, 40)[6..10],
        ["→ Tools", "  Reconnect", "  Exposure", "  Disable"]
    );
    press(&mut panel, KeyCode::Esc);
    open(&mut panel, "broken");
    assert_eq!(
        screen(&panel, 100)[1..11],
        [
            " MCP server broken",
            " /nope",
            " global: /cfg/settings.toml",
            " State: failed",
            " spawn /nope ENOENT",
            " more detail",
            "",
            "→ Reconnect",
            "  Exposure                        direct",
            "  Disable                         saved to the global settings.toml",
        ]
    );
    press(&mut panel, KeyCode::Esc);
    open(&mut panel, "off");
    assert_eq!(
        screen(&panel, 100)[1..7],
        [
            " MCP server off",
            " https://catalog.example/mcp?key=…",
            " global: /cfg/settings.toml",
            " State: disabled",
            "",
            "→ Enable                          saved to the global settings.toml",
        ]
    );
    press(&mut panel, KeyCode::Esc);
    open(&mut panel, "lightpanda");
    assert_eq!(
        screen(&panel, 100)[1..8],
        [
            " MCP server lightpanda",
            " /opt/lightpanda mcp",
            " global: /cfg/settings.toml",
            " State: connecting…",
            "",
            "→ Exposure                        direct",
            "  Disable                         saved to the global settings.toml",
        ]
    );
}

#[test]
fn unavailable_rows_show_their_reason_and_offer_what_a_starting_server_does() {
    let id = SessionId::new();
    let mut view = view(id);
    let reason = "MCP servers are available only to unrestricted root chats.";
    view.restriction = Some(reason.into());
    view.notices = vec!["config: invalid TOML at line 3".into()];
    view.servers = vec![server(
        "notes",
        McpConnectionState::Unavailable {
            reason: reason.into(),
        },
    )];
    let mut panel = Panel::new(id, true);
    panel.update(Ok(view));
    // pi-tui cuts the description at the width less 36 columns.
    let description = format!("unavailable: {reason} · direct · global");
    assert_eq!(
        screen(&panel, 100)[1..6],
        [
            " MCP servers",
            " config: invalid TOML at line 3",
            " MCP servers are available only to unrestricted root chats.",
            "",
            &format!(
                "→ notes                           {}",
                description.chars().take(64).collect::<String>()
            ),
        ]
    );
    press(&mut panel, KeyCode::Enter);
    assert_eq!(
        screen(&panel, 100)[1..9],
        [
            " MCP server notes",
            " /opt/notes",
            " global: /cfg/settings.toml",
            " State: unavailable",
            " MCP servers are available only to unrestricted root chats.",
            "",
            "→ Exposure                        direct",
            "  Disable                         saved to the global settings.toml",
        ]
    );
}

#[test]
fn tools_and_exposure_screens_return_to_the_server_menu() {
    let mut panel = panel(true);
    open(&mut panel, "notes");
    press(&mut panel, KeyCode::Enter);
    assert_eq!(
        screen(&panel, 100),
        [
            rule(100).as_str(),
            " Tools of notes",
            " Exposure direct: declared to the model like built-in tools",
            "",
            "→ write_note                      Write a note",
            "",
            " enter back • escape/ctrl+c back",
            rule(100).as_str(),
        ]
    );
    // Enter on a tool goes back, as Escape does.
    press(&mut panel, KeyCode::Enter);
    assert_eq!(screen(&panel, 100)[1], " MCP server notes");
    press(&mut panel, KeyCode::Down);
    press(&mut panel, KeyCode::Down);
    press(&mut panel, KeyCode::Enter);
    assert_eq!(
        screen(&panel, 100),
        [
            rule(100).as_str(),
            " Exposure of notes",
            " Saved to /cfg/settings.toml.",
            "",
            "    codemode                      called from codemode scripts, which find them with searchTools()",
            "    deferred                      not declared until tool_search loads them, then called directly;",
            "→ ✓ direct                        declared to the model like built-in tools",
            "",
            " enter save • escape/ctrl+c back",
            rule(100).as_str(),
        ]
    );
    // A choice Quip cannot make explains why, on the server's menu, which
    // opens on its first item again.
    press(&mut panel, KeyCode::Up);
    press(&mut panel, KeyCode::Up);
    assert_eq!(press(&mut panel, KeyCode::Enter), Effect::Stay);
    let rows = screen(&panel, 100);
    assert_eq!(
        rows[4..7],
        [
            " State: connected · 1 tool",
            " Quip declares MCP tools directly; codemode exposure is not available.",
            "",
        ]
    );
    assert_eq!(rows[7], "→ Tools                           1 offered");
    // Going back from the chooser leaves no message, on the menu's first
    // item.
    press(&mut panel, KeyCode::Down);
    press(&mut panel, KeyCode::Down);
    press(&mut panel, KeyCode::Enter);
    assert_eq!(screen(&panel, 100)[1], " Exposure of notes");
    press(&mut panel, KeyCode::Esc);
    assert_eq!(
        screen(&panel, 100)[4..7],
        [
            " State: connected · 1 tool",
            "",
            "→ Tools                           1 offered"
        ]
    );
    // So does saving direct after a choice Quip cannot make.
    press(&mut panel, KeyCode::Down);
    press(&mut panel, KeyCode::Down);
    press(&mut panel, KeyCode::Enter);
    press(&mut panel, KeyCode::Up);
    press(&mut panel, KeyCode::Enter);
    assert_eq!(
        screen(&panel, 100)[5],
        " Quip declares MCP tools directly; deferred exposure is not available."
    );
    press(&mut panel, KeyCode::Down);
    press(&mut panel, KeyCode::Down);
    press(&mut panel, KeyCode::Enter);
    assert_eq!(
        panel.list.selected_item().unwrap().value,
        "direct",
        "the chooser opens on the current exposure"
    );
    assert_eq!(press(&mut panel, KeyCode::Enter), Effect::Stay);
    assert_eq!(
        screen(&panel, 100)[4..7],
        [
            " State: connected · 1 tool",
            "",
            "→ Tools                           1 offered"
        ]
    );
    // The tool count includes tools the view had no room for.
    let id = panel.session_id;
    let mut many = view(id);
    many.servers[0].tools_omitted = 2;
    panel.update(Ok(many));
    press(&mut panel, KeyCode::Enter);
    assert_eq!(
        screen(&panel, 100)[2..4],
        [
            " Exposure direct: declared to the model like built-in tools",
            " 2 more tools are not listed.",
        ]
    );
    press(&mut panel, KeyCode::Esc);
    assert_eq!(screen(&panel, 100)[4], " State: connected · 3 tools",);
}

#[test]
fn views_keep_the_selection_by_value_and_a_removed_server_says_so() {
    let mut panel = panel(true);
    let id = panel.session_id;
    press(&mut panel, KeyCode::Down);
    press(&mut panel, KeyCode::Down);
    assert_eq!(panel.list.selected_item().unwrap().value, "zed-2");
    // zed-2 connects and moves down the list; the selection follows it.
    let mut next = view(id);
    next.servers[5].state = McpConnectionState::Connected;
    panel.update(Ok(next.clone()));
    assert_eq!(panel.list.selected_item().unwrap().value, "zed-2");
    assert_eq!(panel.list.selected_index(), 4);
    // Back from a server's menu, the list starts at the top, as in Pi.
    press(&mut panel, KeyCode::Enter);
    press(&mut panel, KeyCode::Down);
    panel.update(Ok(next.clone()));
    assert_eq!(panel.list.selected_item().unwrap().value, "reconnect");
    press(&mut panel, KeyCode::Esc);
    assert_eq!(panel.list.selected_index(), 0);
    open(&mut panel, "zed-2");
    next.servers.remove(5);
    panel.update(Ok(next));
    assert_eq!(
        screen(&panel, 100),
        [
            rule(100).as_str(),
            " zed-2",
            "",
            " This server is no longer configured.",
            "",
            " escape/ctrl+c back",
            rule(100).as_str(),
        ]
    );
    assert_eq!(press(&mut panel, KeyCode::Enter), Effect::Stay);
    press(&mut panel, KeyCode::Char('c'));
    assert_eq!(screen(&panel, 100)[1], " zed-2");
    assert_eq!(
        panel.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Effect::Stay
    );
    assert_eq!(screen(&panel, 100)[1], " MCP servers");
    assert_eq!(press(&mut panel, KeyCode::Esc), Effect::Close);
}

#[test]
fn an_empty_list_names_the_settings_file_and_loading_waits_for_a_view() {
    let id = SessionId::new();
    let mut panel = Panel::new(id, true);
    assert_eq!(
        screen(&panel, 100),
        [
            rule(100).as_str(),
            " MCP servers",
            "",
            " Loading…",
            "",
            rule(100).as_str()
        ]
    );
    assert_eq!(press(&mut panel, KeyCode::Enter), Effect::Stay);
    panel.update(Err(crate::network::MCP_LOST.into()));
    assert_eq!(
        screen(&panel, 100)[1..5],
        [
            " MCP servers",
            " Lost connection to the Quip daemon; retrying…",
            "",
            " Loading…",
        ]
    );
    let mut empty = view(id);
    empty.servers.clear();
    empty.notices = vec!["config: invalid TOML at line 3".into()];
    panel.update(Ok(empty));
    assert_eq!(
        screen(&panel, 100),
        [
            rule(100).as_str(),
            " MCP servers",
            " config: invalid TOML at line 3",
            "",
            " No MCP servers configured. Add them to /cfg/settings.toml under [mcp.servers].",
            "",
            " escape/ctrl+c close",
            rule(100).as_str(),
        ]
    );
    assert_eq!(press(&mut panel, KeyCode::Enter), Effect::Stay);
    assert_eq!(press(&mut panel, KeyCode::Esc), Effect::Close);
    // Escape closes a manager that never received a view.
    let mut waiting = Panel::new(id, true);
    assert_eq!(
        waiting.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Effect::Close
    );
}

#[test]
fn reconnect_names_the_attempt_shown_and_waits_for_a_view_after_a_failure() {
    let mut panel = panel(true);
    open(&mut panel, "broken");
    assert_eq!(
        press(&mut panel, KeyCode::Enter),
        Effect::Send(McpSessionAction::Reconnect {
            server: McpServerRef::Configured("broken".into()),
            expected_attempt: Some(3),
        })
    );
    assert_eq!(screen(&panel, 100)[1], " MCP server broken");
    panel.update(Err(crate::network::MCP_LOST.into()));
    assert_eq!(
        screen(&panel, 100)[5..8],
        [
            " spawn /nope ENOENT",
            " more detail",
            " Lost connection to the Quip daemon; retrying…",
        ]
    );
    assert_eq!(press(&mut panel, KeyCode::Enter), Effect::Stay);
    let id = panel.session_id;
    panel.update(Ok(view(id)));
    assert!(matches!(
        press(&mut panel, KeyCode::Enter),
        Effect::Send(McpSessionAction::Reconnect { .. })
    ));
    // Lightpanda is reconnected by its own reference.
    press(&mut panel, KeyCode::Esc);
    let mut connected = view(id);
    connected.servers[3].state = McpConnectionState::Connected;
    connected.servers[3].attempt = 7;
    panel.update(Ok(connected));
    open(&mut panel, "lightpanda");
    press(&mut panel, KeyCode::Down);
    assert_eq!(
        press(&mut panel, KeyCode::Enter),
        Effect::Send(McpSessionAction::Reconnect {
            server: McpServerRef::Lightpanda,
            expected_attempt: Some(7),
        })
    );
}

#[test]
fn without_a_settings_host_enable_and_disable_are_hidden() {
    let mut panel = panel(false);
    open(&mut panel, "off");
    assert_eq!(
        screen(&panel, 100)[4..],
        [
            " State: disabled",
            "",
            " Nothing to show.",
            "",
            " escape/ctrl+c back",
            &rule(100),
        ]
    );
    press(&mut panel, KeyCode::Esc);
    open(&mut panel, "notes");
    assert_eq!(
        screen(&panel, 100)[6..9],
        [
            "→ Tools                           1 offered",
            "  Reconnect",
            "  Exposure                        direct",
        ]
    );
    assert_eq!(screen(&panel, 100)[9], "");
}

/// A settings host; the terminal worker calls it, so this one never runs.
struct Host;

impl Source for Host {
    fn open(&self, _paths: &RuntimePaths) -> Result<Snapshot, String> {
        Err("not opened in this test".into())
    }
}

fn hosted() -> (App, tempfile::TempDir) {
    let root = tempfile::tempdir().unwrap();
    let mut app = attached();
    app.paths =
        Some(RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap());
    app.settings_source = Some(Arc::new(Host) as Arc<dyn Source>);
    (app, root)
}

/// The view update for the test view of `session_id`.
fn viewed(session_id: SessionId) -> Update {
    Update::McpSession {
        session_id,
        update: McpUpdate::View(Ok(Box::new(view(session_id)))),
    }
}

/// The `/mcp` manager opened over the test view, and the guard the worker
/// would watch.
fn opened(
    app: &mut App,
    messages: &mut mpsc::Receiver<Action>,
    actions: &mpsc::Sender<Action>,
) -> oneshot::Receiver<()> {
    assert!(!app.command("/mcp", actions));
    let session_id = app.session.as_ref().unwrap().id;
    let Ok(Action::McpPanel {
        session_id: id,
        closed,
    }) = messages.try_recv()
    else {
        panic!("the manager did not open");
    };
    assert_eq!(id, session_id);
    app.update(viewed(session_id));
    closed
}

/// The switch the manager asked the worker for.
fn switch(messages: &mut mpsc::Receiver<Action>) -> (McpServerRef, String, bool, String) {
    match messages.try_recv() {
        Ok(Action::McpSwitch(switch)) => (
            switch.server,
            switch.name,
            switch.enabled,
            switch.settings_path,
        ),
        _ => panic!("expected a switch"),
    }
}

#[test]
fn enable_and_disable_go_to_the_worker_and_a_second_switch_is_not_dropped() {
    let (mut app, _root) = hosted();
    let (actions, mut messages) = mpsc::channel(8);
    let closed = opened(&mut app, &mut messages, &actions);
    let panel = app.mcp.panel.as_mut().unwrap();
    open(panel, "off");
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(
        switch(&mut messages),
        (
            McpServerRef::Configured("off".into()),
            "off".into(),
            true,
            PATH.into()
        )
    );
    // A second switch goes to the worker at once, which saves it after the
    // first; the menu opens on its first item again.
    let panel = app.mcp.panel.as_mut().unwrap();
    assert_eq!(panel.list.selected_item().unwrap().value, "enable");
    press(panel, KeyCode::Esc);
    open(panel, "notes");
    for _ in 0..3 {
        press(panel, KeyCode::Down);
    }
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(
        switch(&mut messages),
        (
            McpServerRef::Configured("notes".into()),
            "notes".into(),
            false,
            PATH.into()
        )
    );
    let panel = app.mcp.panel.as_ref().unwrap();
    assert_eq!(panel.list.selected_item().unwrap().value, "tools");
    // The switch is the worker's now: closing the manager sends nothing
    // that could undo it.
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    assert!(app.mcp.panel.is_none());
    assert!(messages.try_recv().is_err());
    drop(closed);
}

#[test]
fn a_failed_switch_shows_on_the_servers_menu_until_its_next_action() {
    let (mut app, _root) = hosted();
    let (actions, mut messages) = mpsc::channel(8);
    let _closed = opened(&mut app, &mut messages, &actions);
    open(app.mcp.panel.as_mut().unwrap(), "off");
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    switch(&mut messages);
    let session_id = app.session.as_ref().unwrap().id;
    let failed = |name: &str| Update::McpSession {
        session_id,
        update: McpUpdate::SwitchFailed {
            name: name.into(),
            message: format!("Could not update {PATH}: conflict: another client saved first"),
        },
    };
    app.update(failed("off"));
    let rows = screen(app.mcp.panel.as_ref().unwrap(), 100);
    assert_eq!(
        rows[5],
        " Could not update /cfg/settings.toml: conflict: another client saved first"
    );
    // The message stays while views arrive and goes with the next action.
    app.update(viewed(session_id));
    assert_eq!(screen(app.mcp.panel.as_ref().unwrap(), 100)[5], rows[5]);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(screen(app.mcp.panel.as_ref().unwrap(), 100)[5], "");
    // Another chat's failure is not this chat's.
    app.update(Update::McpSession {
        session_id: SessionId::new(),
        update: McpUpdate::SwitchFailed {
            name: "off".into(),
            message: "Could not update elsewhere".into(),
        },
    });
    assert_eq!(screen(app.mcp.panel.as_ref().unwrap(), 100)[5], "");
}

#[test]
fn server_messages_outlive_the_manager_but_not_the_chat() {
    let (mut app, _root) = hosted();
    let (actions, mut messages) = mpsc::channel(8);
    let session_id = app.session.as_ref().unwrap().id;
    let exposure = " Quip declares MCP tools directly; codemode exposure is not available.";
    let failure = " Could not update /cfg/settings.toml: conflict: another client saved first";
    let failed = |session_id| Update::McpSession {
        session_id,
        update: McpUpdate::SwitchFailed {
            name: "off".into(),
            message: failure.trim_start().into(),
        },
    };
    let reopen = |app: &mut App, messages: &mut mpsc::Receiver<Action>, name: &str| {
        opened(app, messages, &actions);
        open(app.mcp.panel.as_mut().unwrap(), name);
        screen(app.mcp.panel.as_ref().unwrap(), 100)[5].clone()
    };
    opened(&mut app, &mut messages, &actions);
    let panel = app.mcp.panel.as_mut().unwrap();
    open(panel, "notes");
    press(panel, KeyCode::Up);
    press(panel, KeyCode::Up);
    press(panel, KeyCode::Enter);
    press(panel, KeyCode::Up);
    press(panel, KeyCode::Up);
    press(panel, KeyCode::Enter);
    assert_eq!(screen(app.mcp.panel.as_ref().unwrap(), 100)[5], exposure);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    assert!(app.mcp.panel.is_none());
    // A switch that fails while the manager is closed is kept as well.
    app.update(failed(session_id));
    // Pi keeps a server's message with the server, so the manager shows it
    // again when it reopens.
    assert_eq!(reopen(&mut app, &mut messages, "notes"), exposure);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    assert_eq!(reopen(&mut app, &mut messages, "off"), failure);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    // Another chat's failure is dropped, and attaching another chat drops
    // this chat's messages, as a new Pi session starts its servers afresh.
    app.update(failed(SessionId::new()));
    let session = app.session.clone().unwrap();
    let branch = app.branch.clone().unwrap();
    let mut another = session.clone();
    another.id = SessionId::new();
    another.root_id = another.id;
    for session in [another, session] {
        app.update(Update::Attached {
            ephemeral: false,
            session: Box::new(session),
            branch: branch.clone(),
            nodes: Vec::new(),
            run: None,
        });
    }
    assert_eq!(reopen(&mut app, &mut messages, "off"), "");
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    assert_eq!(reopen(&mut app, &mut messages, "notes"), "");
}

#[test]
fn mcp_entered_during_a_turn_takes_the_editors_place_and_leaves_the_turn_alone() {
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(8);
    let run = running(&app);
    app.update(Update::Run(Some(run)));
    // The turn's receipt has arrived; Enter on `/mcp` runs the command
    // instead of steering the turn.
    assert!(!app.pending);
    app.editor.set_text("/mcp").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert!(app.mcp.panel.is_some());
    assert!(app.editor.is_empty());
    let session_id = app.session.as_ref().unwrap().id;
    let Ok(Action::McpPanel {
        session_id: id,
        mut closed,
    }) = messages.try_recv()
    else {
        panic!("the manager did not open");
    };
    assert_eq!(id, session_id);
    assert!(messages.try_recv().is_err(), "nothing reached the turn");
    let rows = |app: &mut App| -> Vec<String> {
        app.inline_document(60, 40)
            .iter()
            .map(|line| line.to_string().trim_end().to_owned())
            .collect()
    };
    // Pi replaces the editor and keeps the loader above it.
    let screen = rows(&mut app);
    let dock = &screen[screen.len() - 11..];
    assert_eq!(
        dock[..9],
        [
            "",
            &dock[1],
            "",
            &rule(60),
            " MCP servers",
            "",
            " Loading…",
            "",
            &rule(60),
        ]
    );
    assert!(dock[1].ends_with("Working"), "{dock:#?}");
    // Typing and pasting reach neither the editor nor the turn, and Escape
    // closes the manager without pausing the turn.
    app.key(key(KeyCode::Char('x'), KeyModifiers::NONE), &actions);
    app.event(Event::Paste("pasted".into()), &actions);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    assert!(app.editor.is_empty());
    assert!(app.mcp.panel.is_none());
    assert_eq!(
        closed.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed),
        "closing the manager stops its polling"
    );
    assert!(
        messages.try_recv().is_err(),
        "Escape did not pause the turn"
    );
    assert_eq!(app.run.as_ref().unwrap().state, RunState::Running);
    // A draft typed after the manager closed is the editor's again.
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &actions);
    assert_eq!(app.editor.text(), "y");
}

#[test]
fn the_dock_leaves_the_transcript_five_rows_and_the_wheel_scrolls_the_transcript() {
    let mut app = attached();
    let (actions, _messages) = mpsc::channel(8);
    app.command("/mcp", &actions);
    let session_id = app.session.as_ref().unwrap().id;
    app.update(viewed(session_id));
    let dock: Vec<_> = app
        .inline_document(40, 18)
        .iter()
        .rev()
        .take(13)
        .map(|line| line.to_string().trim_end().to_owned())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    assert_eq!(
        dock[..11],
        [
            "",
            &rule(40),
            " MCP servers",
            "",
            "→ broken",
            "  Zed_1",
            "  zed-2",
            "  (1/6)",
            "",
            " enter manage • escape/ctrl+c close",
            &rule(40),
        ]
    );
    // Pi's manager has no mouse handler, so the wheel scrolls the transcript
    // wherever the pointer is, over the transcript or over the list, and the
    // selection stays.
    app.scroll = super::super::scroll::Scroll::laid_out(100, 10);
    let wheel = |kind, row| {
        Event::Mouse(MouseEvent {
            kind,
            column: 2,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };
    for row in [0, 9] {
        let top = app.scroll.top();
        let (_, redraw) = app.event(wheel(MouseEventKind::ScrollUp, row), &actions);
        assert!(redraw);
        assert_eq!(app.scroll.top(), top - 3);
    }
    app.event(wheel(MouseEventKind::ScrollDown, 9), &actions);
    assert_eq!(app.scroll.top(), 87);
    let panel = app.mcp.panel.as_ref().unwrap();
    assert_eq!(panel.list.selected_item().unwrap().value, "broken");
}

#[test]
fn mcp_needs_a_chat_and_answers_arguments_with_pi_usage() {
    let mut app = App::default();
    let (actions, mut messages) = mpsc::channel(8);
    app.editor.set_text("/mcp").unwrap();
    assert!(!app.command("/mcp", &actions));
    assert_eq!(app.status, "Open a chat before using /mcp.");
    assert_eq!(app.editor.text(), "/mcp");
    assert!(messages.try_recv().is_err());

    let mut app = attached();
    app.editor.set_text("/mcp reconnect notes").unwrap();
    app.command("/mcp reconnect notes", &actions);
    assert!(app.mcp.panel.is_none());
    assert!(app.editor.is_empty());
    assert!(messages.try_recv().is_err());
    let rows: Vec<_> = app
        .inline_document(100, 40)
        .iter()
        .map(|line| line.to_string().trim_end().to_owned())
        .collect();
    assert!(
        rows.iter().any(|row| row
            == " Warning: Usage: /mcp, /mcp login [server], /mcp logout [server], /mcp reconnect [server]"),
        "{rows:#?}"
    );
}

#[test]
fn views_for_another_chat_are_dropped_and_attaching_another_chat_closes_the_manager() {
    let mut app = attached();
    let (actions, _messages) = mpsc::channel(8);
    app.command("/mcp", &actions);
    let other = SessionId::new();
    app.update(viewed(other));
    assert!(app.mcp.panel.as_ref().unwrap().view.is_none());
    // Attaching the same chat again keeps it.
    let session = app.session.clone().unwrap();
    let branch = app.branch.clone().unwrap();
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(session.clone()),
        branch: branch.clone(),
        nodes: Vec::new(),
        run: None,
    });
    assert!(app.mcp.panel.is_some());
    let mut another = session;
    another.id = other;
    another.root_id = other;
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(another),
        branch,
        nodes: Vec::new(),
        run: None,
    });
    assert!(app.mcp.panel.is_none());
}

#[test]
fn closing_the_manager_stops_its_polling_even_with_a_full_action_queue() {
    use tokio::sync::oneshot::error::TryRecvError;
    let mut app = attached();
    // The open message still fills the queue when the manager closes.
    let (actions, mut messages) = mpsc::channel(1);
    assert!(!app.command("/mcp", &actions));
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    assert!(app.mcp.panel.is_none());
    let Ok(Action::McpPanel { mut closed, .. }) = messages.try_recv() else {
        panic!("the manager did not open");
    };
    assert_eq!(closed.try_recv(), Err(TryRecvError::Closed));
    // Attaching another chat closes the manager the same way.
    assert!(!app.command("/mcp", &actions));
    let Ok(Action::McpPanel { mut closed, .. }) = messages.try_recv() else {
        panic!("the manager did not open");
    };
    assert_eq!(closed.try_recv(), Err(TryRecvError::Empty));
    let mut another = app.session.clone().unwrap();
    another.id = SessionId::new();
    another.root_id = another.id;
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(another),
        branch: app.branch.clone().unwrap(),
        nodes: Vec::new(),
        run: None,
    });
    assert_eq!(closed.try_recv(), Err(TryRecvError::Closed));
}

/// The transcript's rows at `width`, trimmed.
fn transcript(app: &mut App, width: u16) -> Vec<String> {
    app.transcript
        .rows(width)
        .iter()
        .map(|row| row.to_string().trim_end().to_owned())
        .collect()
}

fn settled(session_id: SessionId, view: McpSessionView) -> Update {
    Update::McpSession {
        session_id,
        update: McpUpdate::Settled(Box::new(view)),
    }
}

#[test]
fn a_settled_chat_warns_about_settings_errors_and_failed_servers() {
    let mut app = attached();
    let session_id = app.session.as_ref().unwrap().id;
    let mut problems = view(session_id);
    problems.notices = vec!["config: TOML parse error at line 3".into()];
    let mut lost = server(
        "lost",
        McpConnectionState::Failed {
            error: String::new(),
        },
    );
    lost.attempt = 4;
    problems.servers.push(lost);
    assert_eq!(
        attention(&problems).as_deref(),
        Some(
            "MCP servers need attention:\n  config: TOML parse error at line 3\n  broken: failed: spawn /nope ENOENT\n  lost: failed: unknown error\nRun /mcp to fix."
        )
    );
    app.update(settled(session_id, problems.clone()));
    // Pi's warning, in the order of the view's servers.
    assert_eq!(
        transcript(&mut app, 100),
        [
            "",
            " Warning: MCP servers need attention:",
            "   config: TOML parse error at line 3",
            "   broken: failed: spawn /nope ENOENT",
            "   lost: failed: unknown error",
            " Run /mcp to fix.",
        ]
    );
    // Another chat's report is not this chat's.
    app.transcript.clear_notices();
    app.update(settled(SessionId::new(), problems.clone()));
    assert!(transcript(&mut app, 100).is_empty());
    // Servers that connect, connect still, are disabled or unavailable need
    // nothing, and a chat that may not use MCP servers reports nothing.
    let mut fine = view(session_id);
    fine.servers
        .retain(|row| !matches!(row.state, McpConnectionState::Failed { .. }));
    fine.servers.push(server(
        "far",
        McpConnectionState::Unavailable {
            reason: "too many chats are using MCP servers; retry shortly".into(),
        },
    ));
    assert_eq!(attention(&fine), None);
    let mut restricted = problems;
    restricted.restriction =
        Some("MCP servers are available only to unrestricted root chats.".into());
    assert_eq!(attention(&restricted), None);
    for view in [fine, restricted] {
        app.update(settled(session_id, view));
    }
    assert!(transcript(&mut app, 100).is_empty());
    // Only settings errors are reported among the notices, as in Pi.
    let mut overridden = view(session_id);
    overridden.servers.clear();
    overridden.notices = vec!["overridden: notes by /project/.pi/mcp.json".into()];
    assert_eq!(attention(&overridden), None);
}

#[test]
fn names_sort_like_javascript_locale_compare() {
    let mut names = ["zed-2", "Zed_1", "b", "B", "a10", "a9", "a-b", "ab", "a_b"];
    names.sort_by(|left, right| collate(left, right));
    assert_eq!(
        names,
        ["a_b", "a-b", "a10", "a9", "ab", "b", "B", "Zed_1", "zed-2"]
    );
}
