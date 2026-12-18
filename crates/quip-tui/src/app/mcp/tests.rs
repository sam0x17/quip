//! Expected screens come from the reference agent 1.8.0: its MCP manager menus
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
        .rows(
            width,
            usize::MAX,
            &crate::keymap::Keymap::defaults(Default::default()),
        )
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
fn the_server_list_sorts_and_describes_servers_like_the_reference() {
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
    // Descriptions go at 40 columns, as in the reference TUI.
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
fn server_menus_offer_the_reference_items_for_each_state() {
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
    // The reference TUI cuts the description at the width less 36 columns.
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
    // Back from a server's menu, the list starts at the top.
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
    // The reference agent keeps a server's message with the server, so the
    // manager shows it again when it reopens.
    assert_eq!(reopen(&mut app, &mut messages, "notes"), exposure);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    assert_eq!(reopen(&mut app, &mut messages, "off"), failure);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    // Another chat's failure is dropped, and attaching another chat drops this
    // chat's messages, as a newly opened chat starts its servers afresh.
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
            names: Default::default(),
            summaries: Default::default(),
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
    // The reference agent replaces the editor and keeps the loader above it.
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
    assert!(dock[1].ends_with("Working (0s)"), "{dock:#?}");
    assert!(
        app.inline_document(120, 40)
            .iter()
            .any(|row| row.to_string().trim_end().ends_with("Working (0s)"))
    );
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
    // The reference agent's manager has no mouse handler, so the wheel scrolls
    // the transcript wherever the pointer is, over the transcript or over the
    // list, and the selection stays.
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
fn mcp_needs_a_chat_and_answers_other_arguments_with_its_usage() {
    let mut app = App::default();
    let (actions, mut messages) = mpsc::channel(8);
    for draft in ["/mcp", "/mcp reconnect notes"] {
        app.editor.set_text(draft).unwrap();
        assert!(!app.command(draft, &actions));
        assert_eq!(app.status, "Open a chat before using /mcp.");
        assert_eq!(app.editor.text(), draft);
        assert!(messages.try_recv().is_err());
    }

    let usage =
        " Warning: Usage: /mcp, /mcp login [server], /mcp logout [server], /mcp reconnect [server]";
    // The reference agent's handler: an unknown action, or a word after the
    // server.
    for draft in [
        "/mcp foo",
        "/mcp foo bar",
        "/mcp reconnect notes now",
        "/mcp login a b",
    ] {
        let mut app = attached();
        app.editor.set_text(draft).unwrap();
        app.command(draft, &actions);
        assert!(app.mcp.panel.is_none());
        assert!(app.editor.is_empty());
        assert!(messages.try_recv().is_err());
        assert_eq!(transcript(&mut app, 100), ["", usage], "{draft}");
    }
}

#[test]
fn mcp_subcommands_ask_the_worker_for_the_chats_view() {
    let mut app = attached();
    let session_id = app.session.as_ref().unwrap().id;
    let (actions, mut messages) = mpsc::channel(8);
    for (draft, command) in [
        ("/mcp reconnect", McpCommand::Reconnect(None)),
        (
            "/mcp  reconnect   notes ",
            McpCommand::Reconnect(Some("notes".into())),
        ),
        ("/mcp login", McpCommand::Login(None)),
        (
            "/mcp logout lightpanda",
            McpCommand::Logout(Some("lightpanda".into())),
        ),
    ] {
        app.editor.set_text(draft).unwrap();
        app.status = "earlier".into();
        assert!(!app.command(draft, &actions));
        assert!(app.editor.is_empty());
        assert!(app.status.is_empty());
        match messages.try_recv() {
            Ok(Action::McpCommand {
                session_id: id,
                command: sent,
            }) => assert_eq!((id, sent), (session_id, command), "{draft}"),
            _ => panic!("{draft} sent nothing"),
        }
    }
    assert!(app.mcp.panel.is_none());
    assert!(transcript(&mut app, 100).is_empty());
}

/// The servers of `view` with only the named ones kept, in this order.
fn only(session_id: SessionId, names: &[&str]) -> McpSessionView {
    let mut view = view(session_id);
    view.servers
        .retain(|row| names.contains(&row.name.as_str()));
    view
}

fn target(view: &McpSessionView, name: &str) -> McpReconnect {
    let row = view.servers.iter().find(|row| row.name == name).unwrap();
    McpReconnect {
        session_id: view.session_id,
        name: name.into(),
        server: row.server.clone(),
        expected_attempt: row.attempt,
    }
}

#[test]
fn subcommands_pick_servers_as_the_reference_does() {
    let id = SessionId::new();
    let all = view(id);
    let reconnect = |name: Option<&str>| McpCommand::Reconnect(name.map(Into::into));
    let none = Picked::Status("No enabled MCP server to reconnect.".into());
    let sign_in =
        "MCP sign-in is not supported. Configure a bearer credential with auth in settings.toml.";
    // A named server must exist and have a connection to reconnect.
    assert_eq!(
        pick(id, &reconnect(Some("nope")), &all),
        Picked::Error("No MCP server named \"nope\".".into())
    );
    assert_eq!(
        pick(id, &reconnect(Some("off")), &all),
        Picked::Error("No enabled MCP server to reconnect.".into())
    );
    for name in ["notes", "broken", "lightpanda", "Zed_1"] {
        assert_eq!(
            pick(id, &reconnect(Some(name)), &all),
            Picked::Reconnect(target(&all, name))
        );
    }
    assert_eq!(target(&all, "notes").expected_attempt, 2);
    assert_eq!(target(&all, "lightpanda").server, McpServerRef::Lightpanda);
    // Without a name: the only candidate, or the only failed or
    // disconnected one, or else a question over every candidate in the
    // view's order.
    assert_eq!(
        pick(id, &reconnect(None), &all),
        Picked::Choose(
            ["notes", "broken", "lightpanda", "Zed_1", "zed-2"]
                .map(|name| target(&all, name))
                .to_vec()
        )
    );
    let mixed = only(id, &["notes", "broken", "lightpanda"]);
    assert_eq!(
        pick(id, &reconnect(None), &mixed),
        Picked::Reconnect(target(&mixed, "broken"))
    );
    let single = only(id, &["off", "notes"]);
    assert_eq!(
        pick(id, &reconnect(None), &single),
        Picked::Reconnect(target(&single, "notes"))
    );
    let healthy = only(id, &["notes", "lightpanda"]);
    assert!(
        matches!(pick(id, &reconnect(None), &healthy), Picked::Choose(servers) if servers.len() == 2)
    );
    // Disabled, starting and unavailable servers have no connection.
    let mut idle = only(id, &["off", "notes"]);
    idle.servers[0].state = McpConnectionState::Starting;
    idle.servers.push(server(
        "far",
        McpConnectionState::Unavailable {
            reason: "Restart the Quip daemon to start Lightpanda.".into(),
        },
    ));
    idle.servers
        .push(server("off", McpConnectionState::Disabled));
    assert_eq!(pick(id, &reconnect(None), &idle), none);
    assert_eq!(
        pick(id, &reconnect(Some("far")), &idle),
        Picked::Error("No enabled MCP server to reconnect.".into())
    );
    // No server signs in with OAuth.
    for command in [McpCommand::Login(None), McpCommand::Logout(None)] {
        assert_eq!(pick(id, &command, &all), Picked::Status(sign_in.into()));
    }
    for command in [
        McpCommand::Login(Some("notes".into())),
        McpCommand::Logout(Some("off".into())),
    ] {
        assert_eq!(pick(id, &command, &all), Picked::Error(sign_in.into()));
    }
    assert_eq!(
        pick(id, &McpCommand::Logout(Some("nope".into())), &all),
        Picked::Error("No MCP server named \"nope\".".into())
    );
}

fn command(session_id: SessionId, command: McpCommand, view: McpSessionView) -> Update {
    Update::McpSession {
        session_id,
        update: McpUpdate::Command {
            command,
            view: Ok(Box::new(view)),
        },
    }
}

#[test]
fn a_picked_server_is_reconnected_and_its_outcome_reported() {
    let mut app = attached();
    let session_id = app.session.as_ref().unwrap().id;
    let (actions, mut messages) = mpsc::channel(8);
    let mixed = only(session_id, &["notes", "broken"]);
    app.update(command(
        session_id,
        McpCommand::Reconnect(None),
        mixed.clone(),
    ));
    assert!(messages.try_recv().is_err(), "sent after the update");
    app.send_mcp_reconnects(&actions);
    match messages.try_recv() {
        Ok(Action::McpReconnect(request)) => assert_eq!(request, target(&mixed, "broken")),
        _ => panic!("nothing reconnected"),
    }
    assert!(messages.try_recv().is_err());
    assert!(!app.mcp.is_open());
    // The reference agent's status with the server's state, or the failure's
    // first line.
    let reconnected = |state, view: Result<McpSessionView, String>| Update::McpSession {
        session_id,
        update: McpUpdate::Reconnected {
            name: "broken".into(),
            server: McpServerRef::Configured("broken".into()),
            view: view.map(|mut view| {
                view.servers[1].state = state;
                Box::new(view)
            }),
        },
    };
    let mut many = mixed.clone();
    many.servers[1].tools = vec![
        McpToolView {
            name: "a".into(),
            description: String::new(),
        };
        2
    ];
    app.update(reconnected(McpConnectionState::Connected, Ok(many)));
    app.update(reconnected(
        McpConnectionState::Failed {
            error: "spawn /nope ENOENT\nmore".into(),
        },
        Ok(mixed.clone()),
    ));
    app.update(reconnected(McpConnectionState::Disabled, Ok(mixed.clone())));
    app.update(reconnected(
        McpConnectionState::Connecting,
        Ok(mixed.clone()),
    ));
    app.update(reconnected(
        McpConnectionState::Connected,
        Err("Lost connection to the Quip daemon.".into()),
    ));
    let mut gone = mixed.clone();
    gone.servers.truncate(1);
    app.update(Update::McpSession {
        session_id,
        update: McpUpdate::Reconnected {
            name: "broken".into(),
            server: McpServerRef::Configured("broken".into()),
            view: Ok(Box::new(gone)),
        },
    });
    // Another chat's outcome is not this chat's.
    app.update(Update::McpSession {
        session_id: SessionId::new(),
        update: McpUpdate::Reconnected {
            name: "broken".into(),
            server: McpServerRef::Configured("broken".into()),
            view: Err("elsewhere".into()),
        },
    });
    assert_eq!(
        transcript(&mut app, 100),
        [
            "",
            " Reconnected to MCP server \"broken\" (connected · 2 tools).",
            "",
            " Error: spawn /nope ENOENT",
            "",
            " Error: MCP server \"broken\" is disabled.",
            "",
            " Error: MCP server \"broken\" is still connecting.",
            "",
            " Error: Lost connection to the Quip daemon.",
            "",
            " Error: No MCP server named \"broken\".",
        ]
    );
}

#[test]
fn subcommand_answers_show_as_notices() {
    let mut app = attached();
    let session_id = app.session.as_ref().unwrap().id;
    let (actions, mut messages) = mpsc::channel(8);
    let all = view(session_id);
    app.update(command(session_id, McpCommand::Login(None), all.clone()));
    app.update(command(
        session_id,
        McpCommand::Reconnect(Some("nope".into())),
        all.clone(),
    ));
    app.update(command(
        session_id,
        McpCommand::Reconnect(None),
        only(session_id, &["off"]),
    ));
    app.update(Update::McpSession {
        session_id,
        update: McpUpdate::Command {
            command: McpCommand::Logout(None),
            view: Err("Lost connection to the Quip daemon.".into()),
        },
    });
    // Another chat's answer is dropped.
    app.update(command(SessionId::new(), McpCommand::Login(None), all));
    app.send_mcp_reconnects(&actions);
    assert!(messages.try_recv().is_err());
    assert_eq!(
        transcript(&mut app, 100),
        [
            "",
            " MCP sign-in is not supported. Configure a bearer credential with auth in settings.toml.",
            "",
            " Error: No MCP server named \"nope\".",
            "",
            " No enabled MCP server to reconnect.",
            "",
            " Error: Lost connection to the Quip daemon.",
        ]
    );
}

/// The dock's last `rows` lines at `width`, trimmed.
fn dock(app: &mut App, width: u16, rows: usize) -> Vec<String> {
    let screen: Vec<_> = app
        .inline_document(width, 40)
        .iter()
        .map(|line| line.to_string().trim_end().to_owned())
        .collect();
    screen[screen.len() - rows..].to_vec()
}

#[test]
fn an_unclear_reconnect_asks_with_a_selector_in_the_editors_place() {
    let (mut app, _root) = hosted();
    let session_id = app.session.as_ref().unwrap().id;
    let (actions, mut messages) = mpsc::channel(8);
    app.editor.set_text("draft").unwrap();
    let all = view(session_id);
    app.update(command(
        session_id,
        McpCommand::Reconnect(None),
        all.clone(),
    ));
    app.send_mcp_reconnects(&actions);
    assert!(messages.try_recv().is_err());
    assert!(app.mcp.is_open());
    // The reference agent's extension selector replaces the editor; the footer
    // stays.
    let rows = dock(&mut app, 60, 20);
    let footer = rows.len() - rows.iter().rposition(|row| row == &rule(60)).unwrap() - 1;
    assert_eq!(
        rows[..rows.len() - footer][rows.len() - footer - 14..],
        [
            "",
            &rule(60),
            "",
            " MCP server",
            "",
            " → notes",
            "   broken",
            "   lightpanda",
            "   Zed_1",
            "   zed-2",
            "",
            " ↑↓ navigate  enter select  escape/ctrl+c cancel",
            "",
            &rule(60),
        ][..]
    );
    // Typing and pasting reach nothing; Ctrl+O still toggles tool output.
    app.key(key(KeyCode::Char('x'), KeyModifiers::NONE), &actions);
    app.event(Event::Paste("pasted".into()), &actions);
    assert_eq!(app.editor.text(), "draft");
    let tools = app.tools;
    app.key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &actions);
    assert_eq!(app.tools, !tools);
    assert!(messages.try_recv().is_err());
    // Enter reconnects the chosen server, with the attempt the view showed.
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    match messages.try_recv() {
        Ok(Action::McpReconnect(request)) => assert_eq!(request, target(&all, "broken")),
        _ => panic!("nothing reconnected"),
    }
    assert!(!app.mcp.is_open());
    assert_eq!(app.editor.text(), "draft");
    // Escape or Ctrl+C cancels without reconnecting anything.
    for cancel in [
        key(KeyCode::Esc, KeyModifiers::NONE),
        key(KeyCode::Char('c'), KeyModifiers::CONTROL),
    ] {
        app.update(command(
            session_id,
            McpCommand::Reconnect(None),
            all.clone(),
        ));
        app.key(cancel, &actions);
        assert!(!app.mcp.is_open());
        assert!(messages.try_recv().is_err());
    }
    // Over an open manager, the question shows first, and the manager
    // again once it is answered.
    let _closed = opened(&mut app, &mut messages, &actions);
    app.update(command(
        session_id,
        McpCommand::Reconnect(None),
        all.clone(),
    ));
    assert_eq!(
        dock(&mut app, 60, 40)
            .iter()
            .filter(|row| *row == " MCP server")
            .count(),
        1
    );
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    assert!(app.mcp.panel.is_some());
    assert!(
        dock(&mut app, 60, 40)
            .iter()
            .any(|row| row == " MCP servers")
    );
    // Attaching another chat drops the question.
    app.update(command(session_id, McpCommand::Reconnect(None), all));
    let mut another = app.session.clone().unwrap();
    another.id = SessionId::new();
    another.root_id = another.id;
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(another),
        branch: app.branch.clone().unwrap(),
        nodes: Vec::new(),
        run: None,
        names: Default::default(),
        summaries: Default::default(),
    });
    assert!(!app.mcp.is_open());
}

/// The screen at 60 columns, trimmed.
fn shown(app: &mut App) -> Vec<String> {
    app.inline_document(60, 40)
        .iter()
        .map(|line| line.to_string().trim_end().to_owned())
        .collect()
}

/// Whether the screen shows `/mcp reconnect`'s question.
fn asks(app: &mut App) -> bool {
    shown(app).iter().any(|row| row == " MCP server")
}

/// Whether some row on screen contains `text`.
fn docked(app: &mut App, text: &str) -> bool {
    shown(app).iter().any(|row| row.contains(text))
}

#[test]
fn a_question_that_arrives_under_a_dialog_waits_and_takes_none_of_its_keys() {
    let ask = |app: &mut App| {
        let session_id = app.session.as_ref().unwrap().id;
        app.update(command(
            session_id,
            McpCommand::Reconnect(None),
            view(session_id),
        ));
    };
    let esc = key(KeyCode::Esc, KeyModifiers::NONE);
    let enter = key(KeyCode::Enter, KeyModifiers::NONE);
    let reconnected = |messages: &mut mpsc::Receiver<Action>, app: &App, name: &str| {
        let session_id = app.session.as_ref().unwrap().id;
        match messages.try_recv() {
            Ok(Action::McpReconnect(request)) => {
                assert_eq!(request, target(&view(session_id), name));
            }
            _ => panic!("nothing reconnected"),
        }
    };

    // The delete dialog stays on screen and keeps its keys: Enter cancels
    // it, as it says, and only then does the question show and take them.
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/delete", &actions);
    assert!(app.delete_dialog.is_some());
    ask(&mut app);
    assert!(app.mcp.is_open());
    assert!(docked(&mut app, "y delete"));
    assert!(!asks(&mut app));
    app.key(enter, &actions);
    assert!(app.delete_dialog.is_none());
    assert!(messages.try_recv().is_err());
    assert!(asks(&mut app));
    app.key(enter, &actions);
    reconnected(&mut messages, &app, "notes");
    assert!(!app.mcp.is_open());
    // And `y` still deletes.
    app.command("/delete", &actions);
    ask(&mut app);
    app.key(key(KeyCode::Char('y'), KeyModifiers::NONE), &actions);
    assert!(matches!(messages.try_recv(), Ok(Action::Delete { .. })));
    assert!(app.mcp.is_open());

    // Typing and pasting reach the rename dialog's editor.
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/rename", &actions);
    ask(&mut app);
    for ch in "abc".chars() {
        app.key(key(KeyCode::Char(ch), KeyModifiers::NONE), &actions);
    }
    app.event(Event::Paste("de".into()), &actions);
    assert_eq!(app.rename_dialog.as_ref().unwrap().text(), "abcde");
    assert!(docked(&mut app, "> abcde"));
    assert!(!asks(&mut app));
    app.key(esc, &actions);
    assert!(app.rename_dialog.is_none());
    assert!(asks(&mut app));
    app.key(esc, &actions);
    assert!(!app.mcp.is_open());
    assert!(messages.try_recv().is_err());

    // The reference agent's import question keeps its keys too.
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/import saved.jsonl", &actions);
    ask(&mut app);
    assert!(docked(&mut app, "Replace current session"));
    assert!(!asks(&mut app));
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(enter, &actions);
    assert!(app.import_prompt.is_none());
    assert!(messages.try_recv().is_err());
    assert!(asks(&mut app));
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(enter, &actions);
    reconnected(&mut messages, &app, "broken");

    // So does the tree, which draws before the question: pasted text goes
    // to its search, and Escape clears it and then closes the tree.
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/tree", &actions);
    assert!(matches!(messages.try_recv(), Ok(Action::ReadTree { .. })));
    ask(&mut app);
    app.event(Event::Paste("abc".into()), &actions);
    assert!(docked(&mut app, "Type to search: abc"));
    assert!(!asks(&mut app));
    app.key(esc, &actions);
    assert!(app.tree.is_some());
    assert!(docked(&mut app, "Session Tree"));
    app.key(esc, &actions);
    assert!(app.tree.is_none());
    assert!(asks(&mut app));
    app.key(esc, &actions);
    assert!(!app.mcp.is_open());
    assert!(messages.try_recv().is_err());

    // A tree writing a branch summary is not drawn, so the question shows
    // over it and Escape cancels the question, not the summary.
    let mut app = attached();
    let (actions, mut messages) = mpsc::channel(8);
    let session_id = app.session.as_ref().unwrap().id;
    app.tree = Some(crate::app::tree::Picker::summarizing(session_id));
    ask(&mut app);
    assert!(asks(&mut app));
    app.key(esc, &actions);
    assert!(!app.mcp.is_open());
    assert!(app.branch_summary_working());
    assert!(messages.try_recv().is_err());
}

#[test]
fn a_picked_reconnect_leaves_a_delete_confirmation_open() {
    let mut app = attached();
    let session_id = app.session.as_ref().unwrap().id;
    let (actions, mut messages) = mpsc::channel(8);
    let all = view(session_id);
    let pick = |app: &mut App, actions: &mpsc::Sender<Action>| {
        app.update(command(
            session_id,
            McpCommand::Reconnect(Some("notes".into())),
            all.clone(),
        ));
        app.send_mcp_reconnects(actions);
    };
    app.command("/delete", &actions);
    pick(&mut app, &actions);
    match messages.try_recv() {
        Ok(Action::McpReconnect(request)) => assert_eq!(request, target(&all, "notes")),
        _ => panic!("nothing reconnected"),
    }
    assert!(app.delete_dialog.is_some());
    assert!(docked(&mut app, "y delete"));
    // The picker's confirmation too, also when the queue is full.
    app.delete_dialog = None;
    app.screen = crate::app::Screen::Picker;
    let mut other = app.session.clone().unwrap();
    other.id = SessionId::new();
    other.root_id = other.id;
    app.picker_delete = Some((other, false));
    pick(&mut app, &actions);
    assert!(matches!(messages.try_recv(), Ok(Action::McpReconnect(_))));
    assert!(app.picker_delete.is_some());
    let (full, _held) = mpsc::channel(1);
    full.try_send(Action::Picker).unwrap();
    pick(&mut app, &full);
    assert_eq!(app.status, "Client queue is busy; try again shortly.");
    assert!(app.picker_delete.is_some());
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
        names: Default::default(),
        summaries: Default::default(),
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
        names: Default::default(),
        summaries: Default::default(),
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
        names: Default::default(),
        summaries: Default::default(),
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
    // The reference agent's warning, in the order of the view's servers.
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
    // Only settings errors are reported among the notices.
    let mut overridden = view(session_id);
    overridden.servers.clear();
    overridden.notices = vec!["overridden: notes by /project/.quip/mcp.json".into()];
    assert_eq!(attention(&overridden), None);
}

/// `/mcp`'s argument items for `text`, as value, label and description.
fn arguments(app: &App, text: &str) -> Option<Vec<(String, String, String)>> {
    app.mcp_arguments(text).map(|items| {
        items
            .into_iter()
            .map(|item| (item.value, item.label, item.description))
            .collect()
    })
}

fn item(value: &str, label: &str, description: &str) -> (String, String, String) {
    (value.into(), label.into(), description.into())
}

#[test]
fn mcp_arguments_complete_from_the_chats_latest_view() {
    let mut app = attached();
    let session_id = app.session.as_ref().unwrap().id;
    let subcommands = [
        item("login ", "login", ""),
        item("logout ", "logout", ""),
        item("reconnect ", "reconnect", ""),
    ];
    assert_eq!(arguments(&app, "").unwrap(), subcommands);
    assert_eq!(arguments(&app, "  lo").unwrap(), subcommands[..2]);
    assert_eq!(arguments(&app, "re").unwrap(), subcommands[2..]);
    assert_eq!(arguments(&app, "x"), None);
    // Servers complete from the chat's latest view, which any view brings,
    // also with the manager closed.
    assert_eq!(arguments(&app, "reconnect "), None);
    app.update(viewed(session_id));
    assert!(app.mcp.panel.is_none());
    assert_eq!(
        arguments(&app, "reconnect ").unwrap(),
        [
            item("reconnect notes", "notes", "connected · 1 tool"),
            item("reconnect broken", "broken", "failed: spawn /nope ENOENT"),
            item("reconnect lightpanda", "lightpanda", "connecting…"),
            item("reconnect Zed_1", "Zed_1", "disconnected"),
            item("reconnect zed-2", "zed-2", "disconnected"),
        ]
    );
    // The reference agent's `startsWith`, which minds case, after any run of
    // spaces.
    assert_eq!(
        arguments(&app, "reconnect  z").unwrap(),
        [item("reconnect zed-2", "zed-2", "disconnected")]
    );
    for text in [
        "reconnect nope",
        "reconnect notes ",
        "reconnect notes now",
        "login ",
        "logout n",
        "status ",
    ] {
        assert_eq!(arguments(&app, text), None, "{text}");
    }
    // A failed request keeps the last view; another chat's view is not this
    // chat's, and attaching another chat forgets it.
    app.update(Update::McpSession {
        session_id,
        update: McpUpdate::View(Err(crate::network::MCP_LOST.into())),
    });
    assert_eq!(arguments(&app, "reconnect n").unwrap().len(), 1);
    let mut other = view(SessionId::new());
    other.servers.truncate(1);
    other.servers[0].name = "elsewhere".into();
    app.update(Update::McpSession {
        session_id: other.session_id,
        update: McpUpdate::View(Ok(Box::new(other))),
    });
    assert_eq!(arguments(&app, "reconnect e"), None);
    let mut another = app.session.clone().unwrap();
    another.id = SessionId::new();
    another.root_id = another.id;
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(another),
        branch: app.branch.clone().unwrap(),
        nodes: Vec::new(),
        run: None,
        names: Default::default(),
        summaries: Default::default(),
    });
    assert_eq!(arguments(&app, "reconnect "), None);
}

#[test]
fn typing_mcp_arguments_opens_a_menu_and_tab_completes_them() {
    let mut app = attached();
    let session_id = app.session.as_ref().unwrap().id;
    app.update(viewed(session_id));
    let (actions, mut messages) = mpsc::channel(4);
    let press = |app: &mut App, code| app.key(key(code, KeyModifiers::NONE), &actions);
    let menu = |app: &App| -> Vec<String> {
        app.input
            .menu
            .render(80, Default::default(), Default::default())
            .iter()
            .map(|line| line.to_string().trim_end().to_owned())
            .collect()
    };
    for ch in "/mcp rec".chars() {
        press(&mut app, KeyCode::Char(ch));
    }
    assert_eq!(menu(&app), ["→ reconnect"]);
    press(&mut app, KeyCode::Tab);
    assert_eq!(app.editor.text(), "/mcp reconnect ");
    press(&mut app, KeyCode::Char('b'));
    assert_eq!(
        menu(&app),
        ["→ broken                          failed: spawn /nope ENOENT"]
    );
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.editor.text(), "/mcp reconnect broken");
    assert!(
        messages.try_recv().is_err(),
        "Enter completed without submitting"
    );
    press(&mut app, KeyCode::Enter);
    match messages.try_recv() {
        Ok(Action::McpCommand { command, .. }) => {
            assert_eq!(command, McpCommand::Reconnect(Some("broken".into())));
        }
        _ => panic!("the subcommand did not run"),
    }
}

#[test]
fn a_closed_managers_unchanged_keepalive_needs_no_frame() {
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    assert!(!app.unchanged_mcp_view(&viewed(id)));
    app.update(viewed(id));
    assert!(app.unchanged_mcp_view(&viewed(id)));
    let mut changed = view(id);
    changed.servers[0].attempt += 1;
    assert!(!app.unchanged_mcp_view(&Update::McpSession {
        session_id: id,
        update: McpUpdate::View(Ok(Box::new(changed))),
    }));
    assert!(!app.unchanged_mcp_view(&Update::McpSession {
        session_id: id,
        update: McpUpdate::Settled(Box::new(view(id))),
    }));
    let (actions, _messages) = mpsc::channel(8);
    app.command("/mcp", &actions);
    assert!(!app.unchanged_mcp_view(&viewed(id)));
}

#[test]
fn project_connections_are_visible_but_cannot_control_a_global_by_name() {
    let mut app = attached();
    let session_id = app.session.as_ref().unwrap().id;
    let mut view = only(session_id, &["notes", "broken", "Zed_1"]);
    view.servers[0].scope = McpServerScope::GlobalWithProjectOverride;
    view.servers[0].override_source = Some("/work/servers.json".into());
    view.servers[1].scope = McpServerScope::Project;
    view.servers[1].source = "/work/servers.json".into();
    let mut panel = Panel::new(session_id, true);
    panel.update(Ok(view.clone()));
    for row in &view.servers[..2] {
        let items = panel.server_items(row);
        assert!(!items.iter().any(|item| matches!(
            item.value.as_str(),
            "reconnect" | "enable" | "disable" | "exposure"
        )));
        for action in ["reconnect", "enable", "disable", "exposure"] {
            assert_eq!(panel.act(row.name.clone(), action), Effect::Stay);
        }
        let named = McpCommand::Reconnect(Some(row.name.clone()));
        assert!(
            matches!(pick(session_id, &named, &view), Picked::Error(message) if message.contains("/trust"))
        );
    }
    assert!(
        panel
            .server_items(&view.servers[0])
            .iter()
            .any(|item| item.value == "tools")
    );
    assert_eq!(
        pick(session_id, &McpCommand::Reconnect(None), &view),
        Picked::Reconnect(target(&view, "Zed_1"))
    );
    app.update(Update::McpSession {
        session_id,
        update: McpUpdate::View(Ok(Box::new(view))),
    });
    assert_eq!(
        arguments(&app, "reconnect ").unwrap(),
        [item("reconnect Zed_1", "Zed_1", "disconnected")]
    );
}
