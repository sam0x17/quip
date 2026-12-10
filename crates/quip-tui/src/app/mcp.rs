//! Pi 1.8.0's `/mcp` manager (`extensions/mcp/index.js` and `ui.js`) over a
//! chat's MCP view from the daemon. The manager replaces the editor in the
//! dock while the network worker polls the view; its controls go to the
//! daemon on the same side connection and never wait for a chat command.
//! See ../PI-LICENSE for the upstream MIT notice.

use super::{
    App,
    dialog::{Frame, ListKey, SelectItem, SelectList},
};
use crate::network::{Action, McpSwitch, McpUpdate};
use crossterm::event::KeyEvent;
use quip_types::{
    McpConnectionState, McpServerRef, McpServerScope, McpServerView, McpSessionAction,
    McpSessionRequest, McpSessionView, SessionId,
};
use ratatui::text::Line;
use std::{cmp::Ordering, collections::BTreeMap};
use tokio::sync::{mpsc, oneshot};

#[cfg(test)]
mod tests;

const TITLE: &str = "MCP servers";
/// Pi's `MCP_USAGE`.
pub(super) const USAGE: &str =
    "Usage: /mcp, /mcp login [server], /mcp logout [server], /mcp reconnect [server]";
/// Pi's `EXPOSURE_DESCRIPTIONS`, in its order.
const EXPOSURES: [(&str, &str); 3] = [
    (
        "codemode",
        "called from codemode scripts, which find them with searchTools()",
    ),
    (
        "deferred",
        "not declared until tool_search loads them, then called directly; no codemode needed",
    ),
    ("direct", "declared to the model like built-in tools"),
];
/// Quip declares every MCP tool to the model like a built-in tool.
const EXPOSURE: &str = "direct";
const SAVED_GLOBAL: &str = "saved to the global settings.toml";
const REMOVED: &str = "This server is no longer configured.";
/// Pi's `menu()` text for an empty list that names none, as a disabled
/// server's menu is without a settings host.
const NOTHING: &str = "Nothing to show.";
const NO_TOOLS: &str = "The server offers no tools.";

/// Pi's `describeState` for a view row, with Quip's `unavailable` rows.
/// `with_error` adds the first line of a failure or of the reason.
pub(super) fn state_text(row: &McpServerView, with_error: bool) -> String {
    let first_line = |text: &str| {
        text.lines()
            .next()
            .filter(|line| !line.is_empty())
            .unwrap_or("unknown error")
            .to_owned()
    };
    match &row.state {
        McpConnectionState::Disabled => "disabled".into(),
        McpConnectionState::Starting => "starting".into(),
        McpConnectionState::Connecting => "connecting…".into(),
        McpConnectionState::Connected => {
            let tools = row.tools.len() + row.tools_omitted as usize;
            format!(
                "connected · {tools} tool{}",
                if tools == 1 { "" } else { "s" }
            )
        }
        McpConnectionState::Disconnected => "disconnected".into(),
        McpConnectionState::Failed { error } if with_error => {
            format!("failed: {}", first_line(error))
        }
        McpConnectionState::Failed { .. } => "failed".into(),
        McpConnectionState::Unavailable { reason } if with_error => {
            format!("unavailable: {}", first_line(reason))
        }
        McpConnectionState::Unavailable { .. } => "unavailable".into(),
    }
}

/// Pi's `reportProblems` once a chat's servers settled: its settings
/// errors, then each failed server, or nothing when none needs the user. A
/// chat that may not use MCP servers starts none, so it reports nothing.
pub(super) fn attention(view: &McpSessionView) -> Option<String> {
    if view.restriction.is_some() {
        return None;
    }
    let lines: Vec<_> = view
        .notices
        .iter()
        .filter(|notice| notice.starts_with("config: "))
        .cloned()
        .chain(
            view.servers
                .iter()
                .filter(|row| matches!(row.state, McpConnectionState::Failed { .. }))
                .map(|row| format!("{}: {}", row.name, state_text(row, true))),
        )
        .map(|line| format!("  {line}"))
        .collect();
    (!lines.is_empty()).then(|| {
        format!(
            "MCP servers need attention:\n{}\nRun /mcp to fix.",
            lines.join("\n")
        )
    })
}

/// Pi's `attentionRank`: servers that need the user first.
fn rank(state: &McpConnectionState) -> u8 {
    match state {
        McpConnectionState::Failed { .. } => 1,
        McpConnectionState::Disconnected => 2,
        McpConnectionState::Connected => 4,
        McpConnectionState::Disabled => 5,
        McpConnectionState::Starting
        | McpConnectionState::Connecting
        | McpConnectionState::Unavailable { .. } => 3,
    }
}

/// JavaScript's `localeCompare` for server names, which hold ASCII letters,
/// digits, `-` and `_`: the root collation puts `_` before `-`, both before
/// digits and digits before letters, compares letters without case first,
/// and then puts lowercase first.
fn collate(left: &str, right: &str) -> Ordering {
    fn primary(byte: u8) -> u16 {
        match byte {
            b'_' => 1,
            b'-' => 2,
            b'0'..=b'9' => 10 + u16::from(byte - b'0'),
            b'a'..=b'z' => 20 + u16::from(byte - b'a'),
            b'A'..=b'Z' => 20 + u16::from(byte - b'A'),
            other => 100 + u16::from(other),
        }
    }
    let primary_order = left.bytes().map(primary).cmp(right.bytes().map(primary));
    primary_order.then_with(|| {
        left.bytes()
            .map(|byte| byte.is_ascii_uppercase())
            .cmp(right.bytes().map(|byte| byte.is_ascii_uppercase()))
    })
}

/// The scope in a list description: Pi's `global, project override`, or
/// the entry's scope.
fn scope_text(scope: McpServerScope) -> &'static str {
    match scope {
        McpServerScope::Global => "global",
        McpServerScope::Project => "project",
        McpServerScope::GlobalWithProjectOverride => "global, project override",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Screen {
    List,
    Server(String),
    Tools(String),
    Exposure(String),
}

/// What the app does after a manager key.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Effect {
    Stay,
    Close,
    /// Send this control for the manager's chat.
    Send(McpSessionAction),
    /// Save the server's enabled flag, then apply it with `Sync`.
    Save {
        server: McpServerRef,
        name: String,
        enabled: bool,
    },
}

/// One open `/mcp` manager. Each screen keeps its selection by value while
/// views arrive, and starts on its first item when it opens, as each of Pi's
/// `menu()` calls does.
pub(super) struct Panel {
    session_id: SessionId,
    screen: Screen,
    view: Option<McpSessionView>,
    /// The last request failure, shown until a view arrives.
    failure: Option<String>,
    list: SelectList,
    /// Each server's last action message, by name (Pi's `server.message`).
    messages: BTreeMap<String, String>,
    /// Whether Enable and Disable can save settings.
    writable: bool,
    /// Held while the manager is open: the worker polls the chat until it is
    /// dropped with the manager.
    _open: Option<oneshot::Sender<()>>,
}

impl Panel {
    pub(super) fn new(session_id: SessionId, writable: bool) -> Self {
        Self {
            session_id,
            screen: Screen::List,
            view: None,
            failure: None,
            list: SelectList::menu(Vec::new()),
            messages: BTreeMap::new(),
            writable,
            _open: None,
        }
    }

    fn row(&self, name: &str) -> Option<&McpServerView> {
        self.view
            .as_ref()?
            .servers
            .iter()
            .find(|row| row.name == name)
    }

    /// A view, or why the last request failed, which keeps the last view.
    pub(super) fn update(&mut self, result: Result<McpSessionView, String>) {
        match result {
            Ok(view) => {
                self.view = Some(view);
                self.failure = None;
            }
            Err(message) => self.failure = Some(message),
        }
        let keep = self.list.selected_item().map(|item| item.value.clone());
        self.rebuild(keep);
    }

    fn show(&mut self, screen: Screen) {
        self.screen = screen;
        self.rebuild(None);
    }

    /// Rebuild the screen's list, selecting `keep`, or the first item when
    /// it is gone, as Pi's menus do. A screen that just opened selects its
    /// default instead.
    fn rebuild(&mut self, keep: Option<String>) {
        let (items, default) = self.items();
        let mut list = SelectList::menu(items);
        if let Some(value) = keep.as_deref().or(default) {
            list.select_value(value);
        }
        self.list = list;
    }

    fn items(&self) -> (Vec<SelectItem>, Option<&'static str>) {
        let Some(view) = &self.view else {
            return (Vec::new(), None);
        };
        match &self.screen {
            Screen::List => {
                let mut rows: Vec<_> = view.servers.iter().collect();
                rows.sort_by(|left, right| {
                    rank(&left.state)
                        .cmp(&rank(&right.state))
                        .then_with(|| collate(&left.name, &right.name))
                });
                let items = rows
                    .into_iter()
                    .map(|row| {
                        SelectItem::new(
                            row.name.clone(),
                            &row.name,
                            format!(
                                "{} · {EXPOSURE} · {}",
                                state_text(row, true),
                                scope_text(row.scope)
                            ),
                        )
                    })
                    .collect();
                (items, None)
            }
            Screen::Server(name) => (
                self.row(name)
                    .map(|row| self.server_items(row))
                    .unwrap_or_default(),
                None,
            ),
            Screen::Tools(name) => (
                self.row(name)
                    .map(|row| {
                        row.tools
                            .iter()
                            .map(|tool| {
                                SelectItem::new(tool.name.clone(), &tool.name, &tool.description)
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                None,
            ),
            Screen::Exposure(_) => (
                EXPOSURES
                    .iter()
                    .map(|(exposure, description)| {
                        let mark = if *exposure == EXPOSURE { "✓ " } else { "  " };
                        SelectItem::new(*exposure, format!("{mark}{exposure}"), description)
                    })
                    .collect(),
                Some(EXPOSURE),
            ),
        }
    }

    /// Pi's `serverMenu` items. Enable and Disable save the global settings
    /// file, so they need the settings host and a server defined there.
    fn server_items(&self, row: &McpServerView) -> Vec<SelectItem> {
        let switch = self.writable && row.scope == McpServerScope::Global;
        let mut items = Vec::new();
        if !row.enabled {
            if switch {
                items.push(SelectItem::new("enable", "Enable", SAVED_GLOBAL));
            }
            return items;
        }
        if row.state == McpConnectionState::Connected {
            let tools = row.tools.len() + row.tools_omitted as usize;
            items.push(SelectItem::new(
                "tools",
                "Tools",
                format!("{tools} offered"),
            ));
        }
        if matches!(
            row.state,
            McpConnectionState::Failed { .. }
                | McpConnectionState::Disconnected
                | McpConnectionState::Connected
        ) {
            items.push(SelectItem::new("reconnect", "Reconnect", ""));
        }
        items.push(SelectItem::new("exposure", "Exposure", EXPOSURE));
        if switch {
            items.push(SelectItem::new("disable", "Disable", SAVED_GLOBAL));
        }
        items
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Effect {
        let result = self.list.key(key);
        if self.view.is_none() {
            // Pi's first screen is replaced at once; Quip's waits for the
            // daemon, so it can be closed meanwhile.
            return if result == ListKey::Cancel {
                Effect::Close
            } else {
                Effect::Stay
            };
        }
        match result {
            ListKey::Ignored | ListKey::Moved => Effect::Stay,
            ListKey::Cancel => self.back(),
            ListKey::Confirm => self.confirm(),
        }
    }

    fn back(&mut self) -> Effect {
        match std::mem::replace(&mut self.screen, Screen::List) {
            Screen::List => return Effect::Close,
            Screen::Server(_) => self.rebuild(None),
            // Pi records each action's result as the server's message, and
            // these two return none.
            Screen::Tools(name) | Screen::Exposure(name) => {
                self.messages.remove(&name);
                self.show(Screen::Server(name));
            }
        }
        Effect::Stay
    }

    fn confirm(&mut self) -> Effect {
        let Some(value) = self.list.selected_item().map(|item| item.value.clone()) else {
            return Effect::Stay;
        };
        match self.screen.clone() {
            Screen::List => self.show(Screen::Server(value)),
            Screen::Server(name) => return self.act(name, &value),
            Screen::Tools(name) => {
                self.messages.remove(&name);
                self.show(Screen::Server(name));
            }
            Screen::Exposure(name) => {
                if value == EXPOSURE {
                    self.messages.remove(&name);
                } else {
                    self.messages.insert(
                        name.clone(),
                        format!(
                            "Quip declares MCP tools directly; {value} exposure is not available."
                        ),
                    );
                }
                self.show(Screen::Server(name));
            }
        }
        Effect::Stay
    }

    /// Pi's `runAction`. Reconnect, Enable and Disable return at once and
    /// report through the server's state, and the menu opens again on its
    /// first item. They wait for a view after a failed request, which would
    /// otherwise act on what may be an old state.
    fn act(&mut self, name: String, action: &str) -> Effect {
        let Some(row) = self.row(&name) else {
            return Effect::Stay;
        };
        let (server, attempt) = (row.server.clone(), row.attempt);
        match action {
            "tools" => self.show(Screen::Tools(name)),
            "exposure" => self.show(Screen::Exposure(name)),
            _ if self.failure.is_some() => {}
            "reconnect" => {
                self.messages.remove(&name);
                self.show(Screen::Server(name));
                return Effect::Send(McpSessionAction::Reconnect {
                    server,
                    expected_attempt: Some(attempt),
                });
            }
            "enable" | "disable" => {
                self.messages.remove(&name);
                self.show(Screen::Server(name.clone()));
                return Effect::Save {
                    server,
                    name,
                    enabled: action == "enable",
                };
            }
            _ => {}
        }
        Effect::Stay
    }

    /// The frame in at most `rows` lines, shrinking only the list.
    pub(super) fn rows(&self, width: u16, rows: usize) -> Vec<Line<'static>> {
        let Some(view) = &self.view else {
            return Frame::loading(TITLE)
                .with_error(self.failure.clone())
                .render_within(width, rows);
        };
        let empty;
        let frame = match &self.screen {
            Screen::List => {
                empty = format!(
                    "No MCP servers configured. Add them to {} under [mcp.servers].",
                    view.settings_path
                );
                let error = view
                    .notices
                    .iter()
                    .chain(&view.restriction)
                    .chain(&self.failure)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n");
                Frame::menu(TITLE, &self.list, &empty, "manage", "close")
                    .with_error(Some(error).filter(|error| !error.is_empty()))
            }
            Screen::Server(name) => match self.row(name) {
                None => Frame::menu(name.clone(), &self.list, REMOVED, "", "back")
                    .with_error(self.failure.clone()),
                Some(row) => {
                    let scope = match row.scope {
                        McpServerScope::Project => "project",
                        McpServerScope::Global | McpServerScope::GlobalWithProjectOverride => {
                            "global"
                        }
                    };
                    let mut details = vec![row.target.clone(), format!("{scope}: {}", row.source)];
                    details.extend(
                        row.override_source
                            .iter()
                            .map(|path| format!("project override: {path}")),
                    );
                    details.push(format!("State: {}", state_text(row, false)));
                    let problem = match &row.state {
                        McpConnectionState::Failed { error } => Some(error),
                        McpConnectionState::Unavailable { reason } => Some(reason),
                        _ => None,
                    };
                    let error = self
                        .messages
                        .get(name)
                        .into_iter()
                        .chain(problem)
                        .chain(&self.failure)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n");
                    Frame::menu(
                        format!("MCP server {name}"),
                        &self.list,
                        NOTHING,
                        "select",
                        "back",
                    )
                    .with_details(details)
                    .with_error(Some(error).filter(|error| !error.is_empty()))
                }
            },
            Screen::Tools(name) => {
                let mut details = vec![format!("Exposure {EXPOSURE}: {}", EXPOSURES[2].1)];
                if let Some(omitted) = self
                    .row(name)
                    .map(|row| row.tools_omitted)
                    .filter(|omitted| *omitted > 0)
                {
                    details.push(format!(
                        "{omitted} more tool{} not listed.",
                        if omitted == 1 { " is" } else { "s are" }
                    ));
                }
                Frame::menu(
                    format!("Tools of {name}"),
                    &self.list,
                    NO_TOOLS,
                    "back",
                    "back",
                )
                .with_details(details)
                .with_error(self.failure.clone())
            }
            Screen::Exposure(name) => {
                let source = self.row(name).map_or(view.settings_path.as_str(), |row| {
                    row.override_source.as_deref().unwrap_or(&row.source)
                });
                Frame::menu(
                    format!("Exposure of {name}"),
                    &self.list,
                    "",
                    "save",
                    "back",
                )
                .with_details(vec![format!("Saved to {source}.")])
                .with_error(self.failure.clone())
            }
        };
        frame.render_within(width, rows)
    }
}

/// The app's `/mcp` state for the attached chat.
#[derive(Default)]
pub(super) struct Manager {
    pub(super) panel: Option<Panel>,
    /// Each server's message while the manager is closed. Pi keeps a
    /// server's message with the server for the session, so the manager
    /// shows it again when it reopens.
    kept: Option<(SessionId, BTreeMap<String, String>)>,
}

impl App {
    /// `/mcp` opens the manager for the attached chat, also while a turn
    /// runs. Arguments get Pi's usage warning until the subcommands exist.
    /// Returns false when the command did not run.
    pub(super) fn open_mcp(&mut self, argument: &str, actions: &mpsc::Sender<Action>) -> bool {
        if !argument.is_empty() {
            self.status.clear();
            self.transcript.add_warning(USAGE.into());
            self.scroll.scroll_to_end();
            return true;
        }
        let Some(session_id) = self.session.as_ref().map(|session| session.id) else {
            self.status = "Open a chat before using /mcp.".into();
            return false;
        };
        let (open, closed) = oneshot::channel();
        if !self.send(actions, Action::McpPanel { session_id, closed }) {
            return false;
        }
        let writable = self.settings_source.is_some() && self.paths.is_some();
        let mut panel = Panel::new(session_id, writable);
        panel._open = Some(open);
        if let Some((_, messages)) = self.mcp.kept.take().filter(|(id, _)| *id == session_id) {
            panel.messages = messages;
        }
        self.mcp.panel = Some(panel);
        self.input.menu.close();
        self.status.clear();
        true
    }

    /// The manager's rows for the dock, under `above` rows of blank line and
    /// loader, or `None` while it is closed. The dock leaves at least five
    /// rows for the transcript, unless the list is down to one row. The tree
    /// draws before the manager, but the two never show together: each takes
    /// every key, and a branch summary holds commands until it ends.
    pub(super) fn mcp_rows(
        &self,
        width: u16,
        height: u16,
        above: usize,
    ) -> Option<Vec<Line<'static>>> {
        let rows = usize::from(height).saturating_sub(5 + above + 2);
        Some(self.mcp.panel.as_ref()?.rows(width, rows))
    }

    /// Whether the manager ignores pasted text, as Pi's does, so the editor
    /// behind it does not take it either.
    pub(super) fn mcp_takes_paste(&self) -> bool {
        self.mcp.panel.is_some() && self.screen != super::Screen::Picker
    }

    /// Closes the manager, which stops its polling, and keeps its messages.
    pub(super) fn close_mcp(&mut self) {
        if let Some(panel) = self.mcp.panel.take() {
            self.mcp.kept = Some((panel.session_id, panel.messages));
        }
    }

    /// A view for the manager, a switch that was not saved, which shows on
    /// the server's menu, also when the manager opens again later, or the
    /// view once attaching the chat connected its servers, which warns
    /// about the ones that need attention.
    pub(super) fn mcp_update(&mut self, session_id: SessionId, update: McpUpdate) {
        let attached = self
            .session
            .as_ref()
            .is_some_and(|session| session.id == session_id);
        let panel = self
            .mcp
            .panel
            .as_mut()
            .filter(|panel| panel.session_id == session_id);
        let (name, message) = match (update, panel) {
            (McpUpdate::Settled(view), _) => {
                if attached && let Some(warning) = attention(&view) {
                    self.transcript.add_warning(warning);
                }
                return;
            }
            (McpUpdate::View(view), Some(panel)) => return panel.update(view.map(|view| *view)),
            (McpUpdate::View(_), None) => return,
            (McpUpdate::SwitchFailed { name, message }, Some(panel)) => {
                panel.messages.insert(name, message);
                return;
            }
            (McpUpdate::SwitchFailed { name, message }, None) => (name, message),
        };
        if attached {
            match &mut self.mcp.kept {
                Some((id, kept)) if *id == session_id => {
                    kept.insert(name, message);
                }
                kept => *kept = Some((session_id, BTreeMap::from([(name, message)]))),
            }
        }
    }

    pub(super) fn mcp_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        let Some(panel) = self.mcp.panel.as_mut() else {
            return;
        };
        let session_id = panel.session_id;
        match panel.key(key) {
            Effect::Stay => {}
            Effect::Close => self.close_mcp(),
            Effect::Send(action) => {
                self.send(
                    actions,
                    Action::McpControl(McpSessionRequest { session_id, action }),
                );
            }
            Effect::Save {
                server,
                name,
                enabled,
            } => self.save_mcp(session_id, server, name, enabled, actions),
        }
    }

    /// Asks the worker to save the flag off the UI thread, after the
    /// switches before it, and then to apply it to the chat.
    fn save_mcp(
        &mut self,
        session_id: SessionId,
        server: McpServerRef,
        name: String,
        enabled: bool,
        actions: &mpsc::Sender<Action>,
    ) {
        let Some(source) = self.settings_source.clone() else {
            return;
        };
        let settings_path = self
            .mcp
            .panel
            .as_ref()
            .and_then(|panel| panel.view.as_ref())
            .map_or_else(
                || "the settings file".to_owned(),
                |view| view.settings_path.clone(),
            );
        self.send(
            actions,
            Action::McpSwitch(McpSwitch {
                session_id,
                server,
                name,
                enabled,
                settings_path,
                source,
            }),
        );
    }
}
