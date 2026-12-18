//! The `/mcp` manager and subcommands over a chat's MCP view from the daemon,
//! after the reference agent 1.8.0's (`extensions/mcp/index.js` and `ui.js`).
//! The manager replaces the editor in the dock while the network worker polls
//! the view; its controls go to the daemon on the same side connection and
//! never wait for a chat command. `/mcp login`, `logout` and `reconnect` pick
//! a server from a view as `pickServer` does, asking with a selector when it
//! is not clear which. The upstream MIT notice is the license file in this
//! crate's `src` directory.

use super::{
    App,
    collate::locale_compare,
    dialog::{Frame, ListKey, SelectItem, SelectList, Selector, SelectorKey},
};
use crate::network::{Action, McpCommand, McpReconnect, McpSwitch, McpUpdate};
use crossterm::event::KeyEvent;
use quip_types::{
    McpConnectionState, McpServerRef, McpServerScope, McpServerView, McpSessionAction,
    McpSessionRequest, McpSessionView, SessionId,
};
use ratatui::text::Line;
use std::collections::BTreeMap;
use tokio::sync::{mpsc, oneshot};

#[cfg(test)]
mod tests;

const TITLE: &str = "MCP servers";
/// The reference agent's `MCP_USAGE`.
pub(super) const USAGE: &str =
    "Usage: /mcp, /mcp login [server], /mcp logout [server], /mcp reconnect [server]";
/// The reference agent's `EXPOSURE_DESCRIPTIONS`, in its order.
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
/// The reference agent's `menu()` text for an empty list that names none, as a
/// disabled server's menu is without a settings host.
const NOTHING: &str = "Nothing to show.";
const NO_TOOLS: &str = "The server offers no tools.";
/// The reference agent's `oauthPick.none` and sign-in refusal in one: Quip's
/// servers sign in with a bearer credential from the settings, never with
/// OAuth.
const NO_SIGN_IN: &str =
    "MCP sign-in is not supported. Configure a bearer credential with auth in settings.toml.";
/// The reference agent's `none` text for `/mcp reconnect`.
const NONE_TO_RECONNECT: &str = "No enabled MCP server to reconnect.";
/// The reference agent's title for `/mcp reconnect`'s question.
const CHOOSE: &str = "MCP server";
/// [`App::send`]'s status when the worker's queue is full.
const QUEUE_BUSY: &str = "Client queue is busy; try again shortly.";

/// The first line of an error, as the reference agent's `firstLine`.
fn first_line(text: &str) -> &str {
    text.lines()
        .next()
        .filter(|line| !line.is_empty())
        .unwrap_or("unknown error")
}

/// The reference agent's `describeState` for a view row, with Quip's
/// `unavailable` rows. `with_error` adds the first line of a failure or of the
/// reason.
pub(super) fn state_text(row: &McpServerView, with_error: bool) -> String {
    match &row.state {
        McpConnectionState::Disabled => "disabled".into(),
        McpConnectionState::Starting if row.scope != McpServerScope::Global => {
            "starts on use".into()
        }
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

/// The reference agent's `reportProblems` once a chat's servers settled: its
/// settings errors, then each failed server, or nothing when none needs the
/// user. A chat that may not use MCP servers starts none, so it reports
/// nothing.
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

/// Whether `/mcp reconnect` can reconnect the server: the reference agent's
/// servers with a connection, which are enabled and have had a connect attempt
/// here.
fn reconnectable(row: &McpServerView) -> bool {
    // A name and attempt identify only a global connection. Project
    // connections depend on the current workspace and its trust decision.
    row.scope == McpServerScope::Global
        && row.enabled
        && matches!(
            row.state,
            McpConnectionState::Connecting
                | McpConnectionState::Connected
                | McpConnectionState::Disconnected
                | McpConnectionState::Failed { .. }
        )
}

/// What a subcommand does once it has the chat's view.
#[derive(Debug, PartialEq, Eq)]
enum Picked {
    /// The reference agent's info notice, a status line.
    Status(String),
    Error(String),
    Reconnect(McpReconnect),
    /// Ask which server, as the reference agent's `ui.select("MCP server",
    /// names)` does.
    Choose(Vec<McpReconnect>),
}

/// The reference agent's `pickServer` for a subcommand. A named server must
/// exist and be eligible; without a name, the only eligible server, or the only
/// one that failed or disconnected, is picked, and otherwise the user chooses.
/// No server is eligible to sign in or out.
fn pick(session_id: SessionId, command: &McpCommand, view: &McpSessionView) -> Picked {
    let (name, reconnect) = match command {
        McpCommand::Login(name) | McpCommand::Logout(name) => (name, false),
        McpCommand::Reconnect(name) => (name, true),
    };
    let target = |row: &McpServerView| McpReconnect {
        session_id,
        name: row.name.clone(),
        server: row.server.clone(),
        expected_attempt: row.attempt,
    };
    if let Some(name) = name {
        return match view.servers.iter().find(|row| row.name == *name) {
            None => Picked::Error(format!("No MCP server named \"{name}\".")),
            Some(row) if reconnect && reconnectable(row) => Picked::Reconnect(target(row)),
            Some(row) if reconnect && row.scope != McpServerScope::Global => Picked::Error(
                "Project MCP servers connect on use. Check /trust for this project.".into(),
            ),
            Some(_) if reconnect => Picked::Error(NONE_TO_RECONNECT.into()),
            Some(_) => Picked::Error(NO_SIGN_IN.into()),
        };
    }
    if !reconnect {
        return Picked::Status(NO_SIGN_IN.into());
    }
    let candidates: Vec<_> = view
        .servers
        .iter()
        .filter(|row| reconnectable(row))
        .collect();
    let preferred: Vec<_> = candidates
        .iter()
        .copied()
        .filter(|row| {
            matches!(
                row.state,
                McpConnectionState::Failed { .. } | McpConnectionState::Disconnected
            )
        })
        .collect();
    match (candidates.as_slice(), preferred.as_slice()) {
        ([], _) => Picked::Status(NONE_TO_RECONNECT.into()),
        ([only], _) | (_, [only]) => Picked::Reconnect(target(only)),
        _ => Picked::Choose(candidates.into_iter().map(target).collect()),
    }
}

/// The reference agent's report once `/mcp reconnect`'s attempt settled: a
/// status line with the server's state, or the error.
fn reconnected(
    name: &str,
    server: &McpServerRef,
    view: Result<&McpSessionView, &str>,
) -> Result<String, String> {
    let row = view?
        .servers
        .iter()
        .find(|row| row.server == *server)
        .ok_or_else(|| format!("No MCP server named \"{name}\"."))?;
    match &row.state {
        McpConnectionState::Failed { error } => Err(first_line(error).into()),
        McpConnectionState::Unavailable { reason } => Err(first_line(reason).into()),
        McpConnectionState::Disabled => Err(format!("MCP server \"{name}\" is disabled.")),
        // The daemon gives up on a connect before the terminal does.
        McpConnectionState::Connecting => {
            Err(format!("MCP server \"{name}\" is still connecting."))
        }
        McpConnectionState::Starting
        | McpConnectionState::Connected
        | McpConnectionState::Disconnected => Ok(format!(
            "Reconnected to MCP server \"{name}\" ({}).",
            state_text(row, true)
        )),
    }
}

/// The reference agent's `attentionRank`: servers that need the user first.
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

/// The scope in a list description: the reference agent's `global, project
/// override`, or the entry's scope.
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
/// views arrive, and starts on its first item when it opens, as each of the
/// reference agent's `menu()` calls does.
pub(super) struct Panel {
    session_id: SessionId,
    screen: Screen,
    view: Option<McpSessionView>,
    /// The last request failure, shown until a view arrives.
    failure: Option<String>,
    list: SelectList,
    /// Each server's last action message, by name (the reference agent's
    /// `server.message`).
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

    /// Rebuild the screen's list, selecting `keep`, or the first item when it
    /// is gone, as the reference agent's menus do. A screen that just opened
    /// selects its default instead.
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
                        .then_with(|| locale_compare(&left.name, &right.name))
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

    /// The reference agent's `serverMenu` items. Enable and Disable save the
    /// global settings file, so they need the settings host and a server
    /// defined there.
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
        if reconnectable(row) && row.state != McpConnectionState::Connecting {
            items.push(SelectItem::new("reconnect", "Reconnect", ""));
        }
        if row.scope == McpServerScope::Global {
            items.push(SelectItem::new("exposure", "Exposure", EXPOSURE));
        }
        if switch {
            items.push(SelectItem::new("disable", "Disable", SAVED_GLOBAL));
        }
        items
    }

    #[cfg(test)]
    pub(super) fn key(&mut self, key: KeyEvent) -> Effect {
        self.key_with(key, &crate::keymap::Keymap::defaults(Default::default()))
    }

    fn key_with(&mut self, key: KeyEvent, keymap: &crate::keymap::Keymap) -> Effect {
        let result = self.list.key_with(key, keymap);
        if self.view.is_none() {
            // The reference agent's first screen is replaced at once; Quip's
            // waits for the daemon, so it can be closed meanwhile.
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
            // The reference agent records each action's result as the server's
            // message, and these two return none.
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

    /// The reference agent's `runAction`. Reconnect, Enable and Disable return
    /// at once and report through the server's state, and the menu opens again
    /// on its first item. They wait for a view after a failed request, which
    /// would otherwise act on what may be an old state.
    fn act(&mut self, name: String, action: &str) -> Effect {
        let Some(row) = self.row(&name) else {
            return Effect::Stay;
        };
        let (server, attempt) = (row.server.clone(), row.attempt);
        match action {
            "tools" => self.show(Screen::Tools(name)),
            "exposure" if row.scope == McpServerScope::Global => self.show(Screen::Exposure(name)),
            _ if self.failure.is_some() => {}
            "reconnect" if reconnectable(row) => {
                self.messages.remove(&name);
                self.show(Screen::Server(name));
                return Effect::Send(McpSessionAction::Reconnect {
                    server,
                    expected_attempt: Some(attempt),
                });
            }
            "enable" | "disable" if self.writable && row.scope == McpServerScope::Global => {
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
    pub(super) fn rows(
        &self,
        width: u16,
        rows: usize,
        keys: &crate::keymap::Keymap,
    ) -> Vec<Line<'static>> {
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
                Frame::menu(TITLE, &self.list, &empty, "manage", "close", keys)
                    .with_error(Some(error).filter(|error| !error.is_empty()))
            }
            Screen::Server(name) => match self.row(name) {
                None => Frame::menu(name.clone(), &self.list, REMOVED, "", "back", keys)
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
                    if row.scope != McpServerScope::Global {
                        details.push("Review project access in /trust.".into());
                    }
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
                        keys,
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
                    keys,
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
                    keys,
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
    /// Each server's message while the manager is closed. The reference agent
    /// keeps a server's message with the server for the session, so the manager
    /// shows it again when it reopens.
    kept: Option<(SessionId, BTreeMap<String, String>)>,
    /// `/mcp reconnect`'s question, which the reference agent's selector asks
    /// in the editor's place, over the manager when it is open.
    choice: Option<Choice>,
    /// Reconnects that subcommands picked from an update, which the app
    /// sends after it.
    reconnects: Vec<McpReconnect>,
    /// The attached chat's latest view, which completes `/mcp reconnect`'s
    /// server as the reference agent completes it from its live servers.
    view: Option<McpSessionView>,
}

impl Manager {
    /// Whether the manager or the server question takes the editor's place.
    pub(super) fn is_open(&self) -> bool {
        self.panel.is_some() || self.choice.is_some()
    }
}

/// `/mcp reconnect`'s server question.
struct Choice {
    selector: Selector,
    /// The servers in the selector's order.
    servers: Vec<McpReconnect>,
}

impl App {
    /// `/mcp` opens the manager for the attached chat, also while a turn runs.
    /// `login`, `logout` and `reconnect` with at most a server name ask the
    /// worker for the chat's view; other arguments get the reference agent's
    /// usage warning. Returns false when the command did not run.
    pub(super) fn open_mcp(&mut self, argument: &str, actions: &mpsc::Sender<Action>) -> bool {
        let mut words = argument.split_whitespace();
        let (action, name, extra) = (words.next(), words.next(), words.next());
        let name = name.map(str::to_owned);
        let command = match action {
            None => None,
            Some(_) if extra.is_some() => return self.mcp_usage(),
            Some("login") => Some(McpCommand::Login(name)),
            Some("logout") => Some(McpCommand::Logout(name)),
            Some("reconnect") => Some(McpCommand::Reconnect(name)),
            Some(_) => return self.mcp_usage(),
        };
        let Some(session_id) = self.session.as_ref().map(|session| session.id) else {
            self.status = "Open a chat before using /mcp.".into();
            return false;
        };
        if let Some(command) = command {
            if !self.send(
                actions,
                Action::McpCommand {
                    session_id,
                    command,
                },
            ) {
                return false;
            }
            self.status.clear();
            return true;
        }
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

    fn mcp_usage(&mut self) -> bool {
        self.status.clear();
        self.transcript.add_warning(USAGE.into());
        self.scroll.scroll_to_end();
        true
    }

    /// A subcommand's outcome: the reference agent's info notice as a status
    /// line, or an error.
    fn mcp_said(&mut self, said: Result<String, String>) {
        match said {
            Ok(status) => self.transcript.add_notice(status, true),
            Err(error) => self.transcript.add_error(format!("Error: {error}")),
        }
        self.scroll.scroll_to_end();
    }

    /// Sends the reconnects that subcommands picked while updates arrived.
    /// These go out with no key from the user, so unlike [`App::send`] they
    /// leave a delete confirmation on screen open.
    pub(super) fn send_mcp_reconnects(&mut self, actions: &mpsc::Sender<Action>) {
        for request in std::mem::take(&mut self.mcp.reconnects) {
            if actions.try_send(Action::McpReconnect(request)).is_err() {
                self.status = QUEUE_BUSY.into();
            }
        }
    }

    /// Whether the server question or the manager is the dock on screen.
    /// The picker, the delete, rename and import dialogs, the model and
    /// settings panels and the tree draw before it, so a question that
    /// arrives while one of them is open waits until it closes. Keys and
    /// pasted text reach the `/mcp` dock only while it is on screen.
    pub(super) fn mcp_shown(&self) -> bool {
        self.mcp.is_open()
            && self.screen != super::Screen::Picker
            && self.delete_dialog.is_none()
            && self.rename_dialog.is_none()
            && self.import_prompt.is_none()
            && !self.models.shown()
            && self.settings.is_none()
            && (self.tree.is_none() || self.branch_summary_working())
    }

    /// The rows of the server question or the manager for the dock, under
    /// `above` rows of blank line and loader, or `None` while both are closed.
    /// The question shows over an open manager, as the reference agent shows
    /// its newest dialog. The manager's dock leaves at least five rows for the
    /// transcript, unless the list is down to one row. Every other dock draws
    /// first, and a tree draws only while it writes no branch summary;
    /// [`App::mcp_shown`] says when these rows are on screen.
    pub(super) fn mcp_rows(
        &self,
        width: u16,
        height: u16,
        above: usize,
    ) -> Option<Vec<Line<'static>>> {
        if let Some(choice) = &self.mcp.choice {
            return Some(choice.selector.render_with(width, &self.keymap));
        }
        let rows = usize::from(height).saturating_sub(5 + above + 2);
        Some(self.mcp.panel.as_ref()?.rows(width, rows, &self.keymap))
    }

    /// Whether the manager or the server question is on screen and ignores
    /// pasted text, as the reference agent's do, so the editor behind them does
    /// not take it either.
    pub(super) fn mcp_takes_paste(&self) -> bool {
        self.mcp_shown()
    }

    /// Closes the manager, which stops its polling, and keeps its messages.
    pub(super) fn close_mcp(&mut self) {
        if let Some(panel) = self.mcp.panel.take() {
            self.mcp.kept = Some((panel.session_id, panel.messages));
        }
    }

    /// Closes the manager and the server question, as the reference agent's
    /// `resetExtensionUI` closes extension dialogs before a reload.
    pub(super) fn close_mcp_dialogs(&mut self) {
        self.close_mcp();
        self.mcp.choice = None;
    }

    /// A closed manager keeps its sessions alive every 20 seconds. An
    /// identical view changes neither the screen nor argument completions.
    /// Open panels still need their replies to settle pending controls.
    pub(super) fn unchanged_mcp_view(&self, update: &crate::network::Update) -> bool {
        matches!(update,
            crate::network::Update::McpSession {
                session_id,
                update: McpUpdate::View(Ok(view)),
            } if !self.mcp.is_open()
                && self.session.as_ref().is_some_and(|session| session.id == *session_id)
                && self.mcp.view.as_ref() == Some(view.as_ref())
        )
    }

    /// A view for the manager, a switch that was not saved, which shows on
    /// the server's menu, also when the manager opens again later, the view
    /// once attaching the chat connected its servers, which warns about the
    /// ones that need attention, or a subcommand's view or outcome.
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
            (McpUpdate::Command { command, view }, _) => {
                if attached {
                    self.mcp_picked(session_id, &command, view);
                }
                return;
            }
            (McpUpdate::Reconnected { name, server, view }, _) => {
                if attached {
                    let view = view.as_deref().map_err(String::as_str);
                    self.mcp_said(reconnected(&name, &server, view));
                }
                return;
            }
            (McpUpdate::View(view), panel) => {
                if attached && let Ok(view) = &view {
                    self.mcp.view = Some(view.as_ref().clone());
                }
                if let Some(panel) = panel {
                    panel.update(view.map(|view| *view));
                }
                return;
            }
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

    /// The reference agent's `getArgumentCompletions` for `/mcp` over the
    /// chat's latest view: the subcommands for the first word, and after
    /// `reconnect ` the servers with a connection whose names start with the
    /// second word. Nothing completes a server to sign in to or a third word.
    pub(super) fn mcp_arguments(&self, text: &str) -> Option<Vec<SelectItem>> {
        // JavaScript's `trimStart().split(/\s+/)`, which ends with an empty
        // word after a space.
        let text = text.trim_start();
        let mut words: Vec<_> = text.split_whitespace().collect();
        if text.is_empty() || text.ends_with(char::is_whitespace) {
            words.push("");
        }
        let items: Vec<_> = match words.as_slice() {
            [action] => ["login", "logout", "reconnect"]
                .into_iter()
                .filter(|item| item.starts_with(action))
                .map(|item| SelectItem::new(format!("{item} "), item, ""))
                .collect(),
            ["reconnect", server] => self
                .mcp
                .view
                .iter()
                .filter(|view| {
                    self.session
                        .as_ref()
                        .is_some_and(|session| session.id == view.session_id)
                })
                .flat_map(|view| &view.servers)
                .filter(|row| reconnectable(row) && row.name.starts_with(server))
                .map(|row| {
                    SelectItem::new(
                        format!("reconnect {}", row.name),
                        &row.name,
                        state_text(row, true),
                    )
                })
                .collect(),
            _ => return None,
        };
        (!items.is_empty()).then_some(items)
    }

    /// Acts on a subcommand once the chat's view arrived.
    fn mcp_picked(
        &mut self,
        session_id: SessionId,
        command: &McpCommand,
        view: Result<Box<McpSessionView>, String>,
    ) {
        let view = match view {
            Ok(view) => view,
            Err(error) => return self.mcp_said(Err(error)),
        };
        match pick(session_id, command, &view) {
            Picked::Status(status) => self.mcp_said(Ok(status)),
            Picked::Error(error) => self.mcp_said(Err(error)),
            Picked::Reconnect(request) => self.mcp.reconnects.push(request),
            Picked::Choose(servers) => {
                let names = servers.iter().map(|server| server.name.clone()).collect();
                self.mcp.choice = Some(Choice {
                    selector: Selector::new(CHOOSE, names),
                    servers,
                });
                self.input.menu.close();
            }
        }
    }

    pub(super) fn mcp_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        if let Some(choice) = self.mcp.choice.as_mut() {
            match choice.selector.key_with(key, &self.keymap) {
                SelectorKey::Ignored | SelectorKey::Moved => {}
                SelectorKey::ToggleTools => self.toggle_tool_output(),
                // The reference agent's `pickServer` does nothing when the
                // question is cancelled.
                SelectorKey::Cancel => self.mcp.choice = None,
                SelectorKey::Confirm => {
                    let Choice { selector, servers } =
                        self.mcp.choice.take().expect("an open question");
                    if let Some(request) = servers.into_iter().nth(selector.selected_index()) {
                        self.send(actions, Action::McpReconnect(request));
                    }
                }
            }
            return;
        }
        let Some(panel) = self.mcp.panel.as_mut() else {
            return;
        };
        let session_id = panel.session_id;
        match panel.key_with(key, &self.keymap) {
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
