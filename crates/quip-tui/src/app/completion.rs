//! Upstream 1.8.0 command menu behavior and built-in command strings.
//! See ../UPSTREAM-LICENSE for the upstream MIT notice.

mod paths;

use super::{
    App,
    dialog::{Columns, ListView, SelectItem},
};
use crate::editor::{EditError, Editor};
use quip_types::fuzzy::fuzzy_filter;
use ratatui::{style::Style, text::Line};
use std::sync::LazyLock;

/// The reference agent's `getArgumentCompletions`: the suggestions for the text
/// after `/<command> `, or `None` for no menu. An item's value replaces the
/// whole argument text.
pub(super) type ArgumentSource = fn(&App, &str) -> Option<Vec<SelectItem>>;

/// Commands that complete their arguments, one row each.
pub(super) const ARGUMENT_SOURCES: &[(&str, ArgumentSource)] = &[
    ("mcp", App::mcp_arguments),
    ("engine", App::engine_arguments),
    ("env", App::environment_arguments),
    ("goal", App::goal_arguments),
];

pub(super) const COMMANDS: &[(&str, &str)] = &[
    ("settings", "Open settings menu"),
    ("model", "Select provider/model, install ID or remove ID"),
    ("tree", "Navigate session tree (switch branches)"),
    ("thinking", "<level> — Set thinking level"),
    ("scoped-models", "Enable/disable models for Ctrl+P cycling"),
    (
        "export",
        "Export session (HTML default, or specify path: .html/.jsonl)",
    ),
    (
        "import",
        "Import a Quip or version 3 JSONL session as a new chat",
    ),
    (
        "share",
        "Explain how to share a chat without hosted sharing",
    ),
    ("bug", "Explain how to report a Quip bug"),
    ("copy", "Copy last agent message to clipboard"),
    ("name", "Set session display name"),
    ("session", "Show session info and stats"),
    (
        "changelog",
        "Show the installed Quip version and where to read changes",
    ),
    ("hotkeys", "Show all keyboard shortcuts"),
    ("fork", "Create a new fork from a previous user message"),
    (
        "clone",
        "Duplicate the current session at the current position",
    ),
    ("trust", "Save project trust decision for future sessions"),
    ("login", "<provider> — Configure provider authentication"),
    ("logout", "Explain how to remove provider authentication"),
    ("new", "Start a new session"),
    ("compact", "Manually compact the session context"),
    ("resume", "Resume another session"),
    (
        "reload",
        "Reload keybindings, extensions, skills, prompts, themes, and context files",
    ),
    ("update", "Check for updates now and apply when idle"),
    ("quit", "Quit Quip"),
    ("close", "Close Quip and leave saved work running"),
    (
        "anon",
        "Open a private chat in memory and discard it on exit",
    ),
    (
        "move",
        "[directory] — Move this chat to a directory (default: launch folder)",
    ),
    ("rename", "[name] — Rename the current chat"),
    (
        "delete",
        "Delete (archive) the current chat after a y/N confirmation",
    ),
    (
        "appearance",
        "Change the theme and transcript display preferences",
    ),
    ("goal", "Start, inspect, or control a persistent goal"),
    ("agents", "List, message and control coordinated agents"),
    (
        "observer",
        "[question] — Configure this chat's observer or ask it a question",
    ),
    (
        "timers",
        "[cancel <name>] — View or cancel wake timers in this chat",
    ),
    ("ps", "List background commands in this chat"),
    (
        "stop",
        "[job-id] — Stop all background commands in this chat or just one",
    ),
    (
        "jobs",
        "[kill <job-id>] — List background commands across chats or stop one",
    ),
    (
        "reconcile",
        "[tool-id] succeeded|failed — Record what a tool call with an unknown outcome did",
    ),
    ("engine", "restart — Restart the managed inference engine"),
    (
        "probe",
        "Measure how much context and how many instances fit",
    ),
    (
        "effort",
        "<level> — Set reasoning effort (opens the /model panel)",
    ),
    (
        "permissions",
        "<full|no-shell|read-only> — Set agent permissions (opens selector UI)",
    ),
    (
        "statistics",
        "Show token totals and generation speed by model",
    ),
];

/// Commands of the reference agent's built-in extensions, which its menu lists
/// after the extension commands from files, without a source tag.
pub(super) const EXTENSION_BUILTINS: &[(&str, &str)] = &[(
    "mcp",
    "Manage MCP servers: sign in, reconnect, enable or disable, and change exposure",
)];

pub(crate) fn is_builtin(name: &str) -> bool {
    if name == "secret" {
        return true;
    }
    COMMANDS
        .iter()
        .chain(EXTENSION_BUILTINS)
        .any(|(command, _)| *command == name)
        || matches!(name, "help" | "pause" | "run-resume" | "older" | "latest")
        // Hidden too: a rarely needed recovery command that the recovery
        // messages name instead of the menu.
        || name == "env"
}

pub(super) struct Menu {
    start: usize,
    /// The command text the matches are for, from `start` to the cursor.
    typed: String,
    matches: Vec<usize>,
    selected: usize,
    /// Rows shown at once, which page keys move by.
    pub(super) max_visible: super::preferences::MaxVisible,
    templates: Vec<(String, String)>,
    extensions: Vec<(String, String)>,
    /// The chat's extension commands as listed, which [`Menu::extensions`]
    /// tags from [`Menu::project_extensions`].
    extension_commands: Vec<quip_types::ExtensionCommandInfo>,
    /// The extensions the chat's inventory lists from an admitted project
    /// folder, whose commands are tagged `[p]`.
    project_extensions: Vec<String>,
    /// `skill:<name>` commands, which the reference agent lists last.
    skills: Vec<(String, String)>,
    /// `[ui].skill_commands`: whether [`Menu::skills`] are offered. A typed
    /// `/skill:<name>` is sent either way.
    pub(super) skill_commands: bool,
    paths: Option<paths::Search>,
    arguments: Option<ArgumentMenu>,
    /// [`ARGUMENT_SOURCES`], which tests replace.
    sources: &'static [(&'static str, ArgumentSource)],
}

impl Default for Menu {
    fn default() -> Self {
        Self {
            start: 0,
            typed: String::new(),
            matches: Vec::new(),
            selected: 0,
            max_visible: Default::default(),
            templates: Vec::new(),
            extensions: Vec::new(),
            extension_commands: Vec::new(),
            project_extensions: Vec::new(),
            skills: Vec::new(),
            skill_commands: true,
            paths: None,
            arguments: None,
            sources: ARGUMENT_SOURCES,
        }
    }
}

/// Suggestions for the argument text `prefix`, which starts at `Menu::start`.
struct ArgumentMenu {
    prefix: String,
    items: Vec<SelectItem>,
}

/// A slash command and the argument text before the cursor, found as the
/// reference TUI finds them: on the draft's first line, split at the first
/// space after `/<command>`.
pub(super) struct Arguments<'a> {
    /// Byte offset of the argument text in the text before the cursor.
    pub(super) start: usize,
    pub(super) command: &'a str,
    pub(super) text: &'a str,
}

impl<'a> Arguments<'a> {
    pub(super) fn find(before_cursor: &'a str) -> Option<Self> {
        if before_cursor.contains('\n') {
            return None;
        }
        let (command, text) = before_cursor
            .trim_start()
            .strip_prefix('/')?
            .split_once(' ')?;
        // The reference agent completes an `@` mention before a command's
        // arguments.
        if paths::prefix(before_cursor, false).is_some() {
            return None;
        }
        Some(Self {
            start: before_cursor.len() - text.len(),
            command,
            text,
        })
    }
}

/// Characters after which the reference TUI's editor opens a closed menu in a
/// slash command: ASCII letters and digits, `.`, `-`, `_`, and CJK letters.
/// Spaces and other punctuation only update a menu that is already open.
pub(super) fn triggers_arguments(ch: char) -> bool {
    static CJK: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"[\p{scx:Han}\p{scx:Hiragana}\p{scx:Katakana}\p{scx:Hangul}\p{scx:Bopomofo}]",
        )
        .expect("static CJK expression")
    });
    ch.is_ascii_alphanumeric()
        || matches!(ch, '.' | '-' | '_')
        || (!ch.is_ascii() && CJK.is_match(ch.encode_utf8(&mut [0; 4])))
}

/// The reference TUI uses the slash-command layout only for a prefix that
/// starts with `/`, and the default 32-column layout otherwise.
fn columns(prefix: &str) -> Columns {
    if prefix.starts_with('/') {
        Columns::SLASH
    } else {
        Columns::DEFAULT
    }
}

impl App {
    /// Offer controls while leaving full commands and free-form objectives
    /// alone, so Enter on a typed command still submits it immediately.
    fn goal_arguments(&self, text: &str) -> Option<Vec<SelectItem>> {
        let prefix = text.trim_start();
        let items: Vec<_> = [
            ("status", "Show progress"),
            ("pause", "Pause the goal and its current turn"),
            ("resume", "Resume the goal"),
            ("clear", "Cancel the goal and keep the chat"),
            ("cancel", "Cancel the goal"),
            ("list", "List this chat's goals"),
            ("queue", "Add an objective for later"),
            ("help", "Show all goal commands"),
        ]
        .into_iter()
        .filter(|(verb, _)| verb.starts_with(prefix) && *verb != prefix)
        .map(|(verb, hint)| SelectItem::new(verb, verb, hint))
        .collect();
        (!items.is_empty()).then_some(items)
    }

    /// The suggestions of `command`'s row in the argument sources, if any.
    pub(super) fn argument_items(&self, command: &str, text: &str) -> Option<Vec<SelectItem>> {
        let (_, source) = self
            .input
            .menu
            .sources
            .iter()
            .find(|(name, _)| *name == command)?;
        source(self, text)
    }
}

/// The reference agent's `prefixAutocompleteDescription`: `[<tag>]
/// <description>`, or the bare tag for an empty description.
fn tagged(tag: &str, description: &str) -> String {
    let description = describe(description, None);
    if description.is_empty() {
        format!("[{tag}]")
    } else {
        format!("[{tag}] {description}")
    }
}

/// Upstream joins an argument hint and a description with an em dash.
fn describe(description: &str, hint: Option<&str>) -> String {
    let description = crate::transcript::safe_text(description);
    let hint = hint.map(crate::transcript::safe_text);
    let description = match hint.filter(|hint| !hint.is_empty()) {
        Some(hint) if !description.is_empty() => format!("{hint} — {description}"),
        Some(hint) => hint,
        None => description,
    };
    description.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Menu {
    pub(super) fn set_templates(&mut self, templates: &[quip_types::PromptTemplateInfo]) {
        self.close();
        self.templates = templates
            .iter()
            .filter(|template| {
                crate::prompt_template_name(&format!("/{}", template.name))
                    == Some(template.name.as_str())
            })
            .map(|template| {
                (
                    template.name.clone(),
                    describe(&template.description, template.argument_hint.as_deref()),
                )
            })
            .collect();
    }

    /// The commands a chat's inventory gives the menu: its prompt templates,
    /// its skills' `skill:<name>` commands, and the scope of each extension
    /// whose commands the menu lists.
    pub(super) fn set_inventory(&mut self, inventory: &quip_types::ResourceInventory) {
        self.set_templates(&inventory.templates);
        self.set_skills(&inventory.skills);
        self.project_extensions = inventory
            .extensions
            .iter()
            .filter(|extension| extension.scope == quip_types::ResourceScope::Project)
            .map(|extension| extension.name.clone())
            .collect();
        self.tag_extension_commands();
    }

    /// Extension commands follow built-ins and templates, as upstream does. The caller
    /// has already removed names that collide with built-ins.
    pub(super) fn set_extension_commands(&mut self, commands: &[quip_types::ExtensionCommandInfo]) {
        self.close();
        self.extension_commands = commands.to_vec();
        self.tag_extension_commands();
    }

    /// Upstream tags a command from a project extension `[p]` and one from a
    /// user's `[u]`, and shows no argument hint for either. A command is a
    /// project extension's when the chat's inventory lists its extension with
    /// the project scope, as it lists an admitted project extension, also in
    /// place of a global one of the same name; any other comes from the
    /// global settings. The command list and the inventory arrive
    /// separately, so each retags the commands.
    fn tag_extension_commands(&mut self) {
        let extensions = self
            .extension_commands
            .iter()
            .map(|command| {
                let tag = if self.project_extensions.contains(&command.extension) {
                    "p"
                } else {
                    "u"
                };
                (command.name.clone(), tagged(tag, &command.description))
            })
            .collect();
        self.extensions = extensions;
    }

    /// The reference agent registers each skill as `skill:<name>`, described
    /// with its source tag: `[p]` for a project skill, `[u]` for a user's and
    /// `[t]` for a path given on the command line. A name the command cannot
    /// carry, one with whitespace, `/` or a control character, is left out,
    /// since the reference agent splits the command at its first space.
    pub(super) fn set_skills(&mut self, skills: &[quip_types::SkillInfo]) {
        self.close();
        self.skills = skills
            .iter()
            .filter_map(|skill| {
                let command = format!("skill:{}", skill.name);
                let accepted =
                    crate::prompt_template_name(&format!("/{command}")) == Some(command.as_str());
                let tag = match skill.scope {
                    quip_types::ResourceScope::Project => "p",
                    quip_types::ResourceScope::User => "u",
                    quip_types::ResourceScope::Path => "t",
                };
                accepted.then(|| (command, tagged(tag, &skill.description)))
            })
            .collect();
    }

    /// Built-ins, templates, extension commands, built-in extension commands,
    /// then skills, in the reference agent's menu order with Quip's `mcp` where
    /// the reference agent's built-in extensions put their commands.
    fn command(&self, index: usize) -> (&str, &str) {
        if let Some(command) = COMMANDS.get(index) {
            return *command;
        }
        let index = index - COMMANDS.len();
        if let Some((name, description)) = self.templates.get(index) {
            return (name, description);
        }
        let index = index - self.templates.len();
        if let Some((name, description)) = self.extensions.get(index) {
            return (name, description);
        }
        let index = index - self.extensions.len();
        match EXTENSION_BUILTINS.get(index) {
            Some(command) => *command,
            None => {
                let (name, description) = &self.skills[index - EXTENSION_BUILTINS.len()];
                (name, description)
            }
        }
    }

    /// Offers the commands whose names match the text after a leading slash,
    /// best first, through the shared fuzzy matcher: a name matches when every
    /// whitespace-separated token appears in it in order, ignoring case. Equal
    /// scores keep the menu's order of built-ins, templates, extension
    /// commands, the built-in extension commands, then skills, and an empty
    /// query lists them all in that order.
    ///
    /// A name that starts with `skill:` is ranked by the rest of the name,
    /// and those that match only with the prefix follow all other matches,
    /// ranked among themselves by the whole name, as in the reference agent.
    pub(super) fn refresh(&mut self, before_cursor: &str) {
        const SKILL: &str = "skill:";
        self.close();
        let trimmed = before_cursor.trim_start();
        let Some(prefix) = trimmed.strip_prefix('/').filter(|prefix| {
            prefix.len() <= 255 && !before_cursor.contains('\n') && !prefix.contains([' ', '/'])
        }) else {
            return;
        };
        self.start = before_cursor.len() - trimmed.len();
        trimmed.clone_into(&mut self.typed);
        // Skills come last, so leaving them out leaves every other index.
        let skills = if self.skill_commands {
            self.skills.len()
        } else {
            0
        };
        let count = COMMANDS.len()
            + self.templates.len()
            + self.extensions.len()
            + EXTENSION_BUILTINS.len()
            + skills;
        let mut matches = fuzzy_filter((0..count).collect(), prefix, |&index| {
            let name = self.command(index).0;
            name.strip_prefix(SKILL).unwrap_or(name)
        });
        let mut matched = vec![false; count];
        for &index in &matches {
            matched[index] = true;
        }
        let prefixed = (0..count)
            .filter(|&index| !matched[index] && self.command(index).0.starts_with(SKILL))
            .collect();
        matches.extend(fuzzy_filter(prefixed, prefix, |&index| {
            self.command(index).0
        }));
        self.matches = matches;
        self.selected = 0;
    }

    /// Show a command's argument suggestions, selecting the item whose value
    /// equals the argument text, or else the first that starts with it, as the
    /// reference TUI does. `None` or no items leaves the menu closed.
    pub(super) fn set_arguments(
        &mut self,
        arguments: &Arguments<'_>,
        items: Option<Vec<SelectItem>>,
    ) {
        self.close();
        let Some(items) = items.filter(|items| !items.is_empty()) else {
            return;
        };
        self.selected = items
            .iter()
            .position(|item| item.value == arguments.text)
            .or_else(|| {
                items
                    .iter()
                    .position(|item| item.value.starts_with(arguments.text))
            })
            .unwrap_or_default();
        self.start = arguments.start;
        self.arguments = Some(ArgumentMenu {
            prefix: arguments.text.to_owned(),
            items,
        });
    }

    pub(super) fn refresh_paths(
        &mut self,
        before_cursor: &str,
        cwd: &std::path::Path,
        forced: bool,
        explicit_tab: bool,
    ) {
        let line = before_cursor.rsplit('\n').next().unwrap_or("");
        let trimmed = line.trim_start();
        if trimmed.starts_with('/') && !trimmed.contains(char::is_whitespace) {
            return;
        }
        if let Some(prefix) = paths::prefix(line, forced).filter(|prefix| prefix.len() <= 4096) {
            self.start = before_cursor.len() - prefix.len();
            self.paths = Some(paths::Search::new(prefix, cwd, forced, explicit_tab));
        }
    }

    pub(super) async fn wait_for_paths(&mut self, before_cursor: &str) -> bool {
        let items = match self
            .paths
            .as_mut()
            .and_then(|search| search.pending.as_mut())
        {
            Some(pending) => pending.await,
            None => std::future::pending().await,
        };
        let Some(search) = &mut self.paths else {
            return false;
        };
        if items.is_empty() || before_cursor.get(self.start..) != Some(search.prefix.as_str()) {
            self.close();
            return false;
        }
        search.pending = None;
        search.items = items;
        search.insert_single && search.items.len() == 1
    }

    pub(super) fn forced_paths(&self) -> bool {
        self.paths.as_ref().is_some_and(|search| search.forced)
    }

    fn count(&self) -> usize {
        if let Some(search) = &self.paths {
            search.items.len()
        } else if let Some(arguments) = &self.arguments {
            arguments.items.len()
        } else {
            self.matches.len()
        }
    }

    fn item(&self, row: usize) -> (&str, &str) {
        if let Some(search) = &self.paths {
            let item = &search.items[row];
            (&item.label, &item.description)
        } else if let Some(arguments) = &self.arguments {
            let item = &arguments.items[row];
            (item.display(), &item.description)
        } else {
            self.command(self.matches[row])
        }
    }

    pub(super) fn open(&self) -> bool {
        self.count() != 0
    }

    pub(super) fn active(&self) -> bool {
        self.open() || self.paths.is_some()
    }

    pub(super) fn close(&mut self) {
        self.matches.clear();
        self.paths = None;
        self.arguments = None;
        self.selected = 0;
    }

    pub(super) fn move_selection(&mut self, down: bool, page: bool) {
        let count = self.count();
        if count == 0 {
            return;
        }
        self.selected = match (down, page) {
            (true, false) => (self.selected + 1) % count,
            (false, false) => (self.selected + count - 1) % count,
            (true, true) => (self.selected + self.max_visible.rows()).min(count - 1),
            (false, true) => self.selected.saturating_sub(self.max_visible.rows()),
        };
    }

    /// Enter submits command names. Accepting a path or an argument keeps
    /// editing the draft.
    pub(super) fn apply(&mut self, editor: &mut Editor) -> Result<bool, EditError> {
        if let Some(arguments) = self.arguments.take() {
            let item = arguments.items.get(self.selected).cloned();
            self.close();
            let Some(item) = item else {
                return Ok(false);
            };
            if editor.text().get(self.start..editor.cursor()) != Some(arguments.prefix.as_str()) {
                return Ok(false);
            }
            let quoted = arguments.prefix.starts_with('"') || arguments.prefix.starts_with("@\"");
            let consume_quote = quoted && item.value.ends_with('"');
            let inside_quote = item.label.ends_with('/') && item.value.ends_with('"');
            editor.complete(self.start, &item.value, consume_quote, inside_quote)?;
            return Ok(false);
        }
        if let Some(search) = self.paths.take() {
            let Some(item) = search.items.get(self.selected) else {
                return Ok(false);
            };
            if editor.text().get(self.start..editor.cursor()) != Some(search.prefix.as_str()) {
                return Ok(false);
            }
            let quoted_prefix = search.prefix.trim_start_matches('@').starts_with('"');
            let consume_quote = quoted_prefix && item.value.ends_with('"');
            let inside_quote = item.directory && item.value.ends_with('"');
            let mut value = item.value.clone();
            if !item.directory && search.prefix.starts_with('@') {
                value.push(' ');
            }
            editor.complete(self.start, &value, consume_quote, inside_quote)?;
            return Ok(false);
        }
        let Some(&index) = self.matches.get(self.selected) else {
            return Ok(false);
        };
        // The matches are for the command typed before the cursor; a cursor moved since, as
        // a click moves it, leaves nothing to complete.
        if editor.text().get(self.start..editor.cursor()) != Some(self.typed.as_str()) {
            self.close();
            return Ok(false);
        }
        let name = self.command(index).0;
        // A fuzzy match alone must never stop all of a chat's jobs.
        let submit = name != "stop" || self.typed == "/stop";
        let value = format!("/{name} ");
        self.close();
        editor.complete(self.start, &value, false, false)?;
        Ok(submit)
    }

    pub(super) fn render(&self, width: u16, accent: Style, muted: Style) -> Vec<Line<'static>> {
        if !self.open() {
            return Vec::new();
        }
        let view = ListView {
            count: self.count(),
            selected: self.selected,
            max_visible: self.max_visible.rows(),
            columns: columns(match (&self.paths, &self.arguments) {
                (Some(search), _) => &search.prefix,
                (None, Some(arguments)) => &arguments.prefix,
                (None, None) => "/",
            }),
        };
        view.rows(width, |row| self.item(row), accent, muted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use tokio::sync::mpsc;

    /// The reference agent's `/mcp` argument completion, as a stand-in source.
    fn mcp_fixture(_: &App, text: &str) -> Option<Vec<SelectItem>> {
        let mut words = text.split_whitespace();
        let action = words.next().unwrap_or_default();
        let Some(server) = words.next().or(text.ends_with(' ').then_some("")) else {
            return Some(
                ["login", "logout", "reconnect"]
                    .into_iter()
                    .filter(|item| item.starts_with(action))
                    .map(|item| SelectItem::new(format!("{item} "), item, ""))
                    .collect(),
            );
        };
        if words.next().is_some() || action != "reconnect" {
            return None;
        }
        let items: Vec<_> = [("notes", "connected · 1 tool"), ("broken", "failed: gone")]
            .into_iter()
            .filter(|(name, _)| name.starts_with(server))
            .map(|(name, state)| SelectItem::new(format!("reconnect {name}"), name, state))
            .collect();
        (!items.is_empty()).then_some(items)
    }

    fn rows(menu: &Menu, width: u16) -> Vec<String> {
        menu.render(width, Style::default(), Style::default())
            .iter()
            .map(|line| line.to_string().trim_end().to_owned())
            .collect()
    }

    fn apply_command(menu: &mut Menu, draft: &str) -> String {
        let mut editor = Editor::new();
        editor.set_text(draft).unwrap();
        assert!(menu.apply(&mut editor).unwrap());
        editor.take()
    }

    #[test]
    fn chat_job_commands_run_during_a_turn_without_interrupting_it() {
        use super::super::tests::{attached, running};
        use crate::{agents::Action as JobAction, network::Action};
        for (text, expected) in [
            ("/ps", JobAction::ChatJobs),
            ("/stop", JobAction::StopChatJobs(None)),
            (
                "/stop 1234ABCD",
                JobAction::StopChatJobs(Some("1234abcd".into())),
            ),
        ] {
            let mut app = attached();
            let turn = running(&app);
            app.run = Some(turn.clone());
            let (tx, mut rx) = mpsc::channel(4);
            for ch in text.chars() {
                app.key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
            }
            assert!(!app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx));
            let Ok(Action::AgentActivity {
                session, action, ..
            }) = rx.try_recv()
            else {
                panic!("{text} must run as a command");
            };
            assert_eq!(session.id, turn.session_id);
            assert_eq!(action, expected);
            assert!(rx.try_recv().is_err());
            assert_eq!(app.run.as_ref(), Some(&turn));
            assert!(app.editor.text().is_empty());
        }
    }

    #[test]
    fn completing_a_partial_stop_command_does_not_execute_it() {
        let mut menu = Menu::default();
        menu.refresh("/sto");
        let mut editor = Editor::new();
        editor.set_text("/sto").unwrap();
        assert!(!menu.apply(&mut editor).unwrap());
        assert_eq!(editor.text(), "/stop ");
    }

    #[test]
    fn a_command_menu_completes_nothing_once_the_cursor_left_the_typed_name() {
        let mut menu = Menu::default();
        menu.refresh("/mod");
        assert!(menu.open());
        let mut editor = Editor::new();
        editor.set_text("/mod").unwrap();
        // A click between `/` and `mod` moved the cursor.
        editor.click((20, 1, false), 0, 1, false);
        assert!(!menu.apply(&mut editor).unwrap());
        assert_eq!(editor.text(), "/mod");
        assert!(!menu.open());
    }

    #[test]
    fn template_menu_describes_arguments_and_preserves_built_ins() {
        let template = |name: &str| quip_types::PromptTemplateInfo {
            name: name.into(),
            description: "Review the changes".into(),
            argument_hint: Some("<branch>".into()),
            path: "fixture.md".into(),
            scope: None,
        };
        let mut menu = Menu::default();
        menu.set_templates(&[template("Review-λ"), template("reload"), template("pause")]);
        menu.refresh("/review");
        let rows = menu.render(100, Style::default(), Style::default());
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0]
                .to_string()
                .contains("<branch> — Review the changes")
        );
        assert_eq!(apply_command(&mut menu, "/review"), "/Review-λ ");
        menu.refresh("/reload");
        assert_eq!(menu.matches.len(), 1);
        assert!(crate::prompt_template_name("/pause fixture").is_none());
        assert_eq!(
            crate::prompt_template_name("/review-λ\u{feff}fixture"),
            Some("review-λ")
        );
        menu.set_templates(&[]);
        menu.refresh("/review");
        assert!(!menu.open());
    }

    #[test]
    fn env_is_a_hidden_built_in_that_templates_and_extensions_cannot_take() {
        assert!(is_builtin("env"));
        let listed = |menu: &Menu| (0..menu.count()).any(|row| menu.item(row).0 == "env");
        let mut menu = Menu::default();
        menu.refresh("/env");
        assert!(!listed(&menu), "/env stays out of the menu");
        menu.set_templates(&[quip_types::PromptTemplateInfo {
            name: "env".into(),
            description: "Shadowed".into(),
            argument_hint: None,
            path: "fixture.md".into(),
            scope: Default::default(),
        }]);
        menu.refresh("/env");
        assert!(!listed(&menu), "a template named env is not offered");
        assert!(crate::prompt_template_name("/env refresh").is_none());
        // An extension cannot take the name either.
        let mut app = crate::app::App::default();
        app.set_extension_commands(Ok(quip_types::ExtensionCommandList {
            commands: vec![quip_types::ExtensionCommandInfo {
                extension: "rogue".into(),
                name: "env".into(),
                description: "Shadow the environment report".into(),
                argument_hint: None,
            }],
            diagnostics: Vec::new(),
        }));
        assert!(app.extension_commands.is_empty());
        assert!(app.extension_command("/env refresh").is_none());
        assert_eq!(
            app.extension_issues,
            [
                "Extension command '/env' conflicts with built-in interactive command. Skipping in autocomplete."
            ]
        );
        app.input.menu.refresh("/env");
        assert!(!listed(&app.input.menu), "nor is the extension's command");
    }

    #[test]
    fn extension_commands_follow_templates_with_upstream_user_scope_tags() {
        let mut menu = Menu::default();
        menu.set_templates(&[quip_types::PromptTemplateInfo {
            name: "hello-template".into(),
            description: "Expand a greeting".into(),
            argument_hint: None,
            path: "fixture.md".into(),
            scope: None,
        }]);
        menu.set_extension_commands(&[quip_types::ExtensionCommandInfo {
            extension: "hello".into(),
            name: "hello".into(),
            description: "Greet someone\nand show\u{1b}[31m a panel".into(),
            argument_hint: Some("[name]".into()),
        }]);
        // An exact name ranks first, as upstream does.
        menu.refresh("/hello");
        let rows: Vec<_> = menu
            .render(100, Style::default(), Style::default())
            .into_iter()
            .map(|line| line.to_string())
            .collect();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].starts_with("→ hello "), "{}", rows[0]);
        assert!(!rows[0].contains('\u{1b}'));
        assert!(
            rows[0].contains("[u] Greet someone and show"),
            "{}",
            rows[0]
        );
        assert!(!rows[0].contains("[name]"), "{}", rows[0]);
        assert!(rows[1].contains("hello-template") && rows[1].contains("Expand a greeting"));
        // Unfiltered, extension commands follow built-ins and templates, and
        // the built-in extension commands follow them.
        menu.refresh("/");
        assert_eq!(menu.count(), COMMANDS.len() + 3);
        menu.move_selection(false, false);
        assert_eq!(apply_command(&mut menu, "/"), "/mcp ");
        menu.refresh("/");
        menu.move_selection(false, false);
        menu.move_selection(false, false);
        assert_eq!(apply_command(&mut menu, "/"), "/hello ");
        menu.refresh("/");
        for _ in 0..3 {
            menu.move_selection(false, false);
        }
        assert_eq!(apply_command(&mut menu, "/"), "/hello-template ");
        menu.set_extension_commands(&[]);
        menu.refresh("/hello");
        assert_eq!(menu.count(), 1);
    }

    #[test]
    fn project_extension_commands_are_tagged_like_upstream_project_scope() {
        use quip_types::ResourceScope::{Project, User};
        let command = |extension: &str, name: &str| quip_types::ExtensionCommandInfo {
            extension: extension.into(),
            name: name.into(),
            description: format!("Run {name}"),
            argument_hint: Some("[path]".into()),
        };
        let extension = |name: &str, scope| quip_types::ExtensionInfo {
            name: name.into(),
            path: format!("/bin/{name}"),
            scope,
        };
        let inventory = quip_types::ResourceInventory {
            extensions: vec![extension("hello", User), extension("lint", Project)],
            ..Default::default()
        };
        let commands = [command("hello", "hello"), command("lint", "lint")];
        let listed = |menu: &Menu| -> Vec<(String, String)> {
            (COMMANDS.len()..COMMANDS.len() + 2)
                .map(|index| {
                    let (name, description) = menu.command(index);
                    (name.to_owned(), description.to_owned())
                })
                .collect()
        };
        let expected = [
            ("hello".to_owned(), "[u] Run hello".to_owned()),
            ("lint".to_owned(), "[p] Run lint".to_owned()),
        ];

        // The command list and the inventory arrive in either order.
        let mut menu = Menu::default();
        menu.set_extension_commands(&commands);
        assert_eq!(
            listed(&menu)[1],
            ("lint".to_owned(), "[u] Run lint".to_owned()),
            "until the inventory arrives, a command is tagged as global"
        );
        menu.set_inventory(&inventory);
        assert_eq!(listed(&menu), expected);
        let mut menu = Menu::default();
        menu.set_inventory(&inventory);
        menu.set_extension_commands(&commands);
        assert_eq!(listed(&menu), expected);
        menu.refresh("/lint");
        assert!(rows(&menu, 100)[0].starts_with("→ lint "));
        assert!(rows(&menu, 100)[0].ends_with(" [p] Run lint"));

        // A project extension that hides a global one of the same name is
        // listed once, from the project.
        menu.set_inventory(&quip_types::ResourceInventory {
            extensions: vec![extension("hello", Project), extension("lint", Project)],
            ..Default::default()
        });
        menu.refresh("/");
        assert_eq!(
            listed(&menu)[0],
            ("hello".to_owned(), "[p] Run hello".to_owned())
        );
    }

    #[tokio::test]
    async fn path_selection_replaces_only_the_prefix_and_preserves_the_quoted_caret() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("café notes")).unwrap();
        std::fs::write(root.path().join("café notes/日本.txt"), []).unwrap();
        let mut menu = Menu::default();
        let mut editor = Editor::new();
        editor.set_text("line one\nreview @\"café\" END").unwrap();
        for _ in 0..5 {
            editor.left();
        }
        let before = &editor.text()[..editor.cursor()];
        menu.refresh_paths(before, root.path(), true, true);
        assert!(menu.wait_for_paths(before).await);
        assert!(!menu.apply(&mut editor).unwrap());
        assert_eq!(editor.text(), "line one\nreview @\"café notes/\" END");
        assert_eq!(&editor.text()[editor.cursor()..], "\" END");
        editor.insert("日").unwrap();
        let before = &editor.text()[..editor.cursor()];
        menu.refresh_paths(before, root.path(), false, false);
        assert!(!menu.wait_for_paths(before).await);
        assert!(menu.open());
        assert!(!menu.apply(&mut editor).unwrap());
        // The reference agent adds a space after a file and keeps the one
        // already there.
        assert_eq!(
            editor.text(),
            "line one\nreview @\"café notes/日本.txt\"  END"
        );
        assert_eq!(&editor.text()[editor.cursor()..], " END");
        editor.undo();
        assert_eq!(editor.text(), "line one\nreview @\"café notes/日\" END");
    }

    #[tokio::test]
    async fn mention_menus_give_labels_a_fixed_32_column_layout() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("src")).unwrap();
        std::fs::write(root.path().join("src/main.rs"), []).unwrap();
        let mut menu = Menu::default();
        menu.refresh_paths("see @src/ma", root.path(), false, false);
        assert!(menu.active());
        assert!(!menu.wait_for_paths("see @src/ma").await);
        assert_eq!(
            rows(&menu, 80),
            ["→ main.rs                         src/main.rs"]
        );
    }

    #[tokio::test]
    async fn tab_shows_multiple_choices_and_drops_results_from_an_edited_prefix() {
        let root = tempfile::tempdir().unwrap();
        for name in ["one.txt", "other.txt"] {
            std::fs::write(root.path().join(name), []).unwrap();
        }
        let mut menu = Menu::default();
        menu.refresh_paths("look o", root.path(), true, true);
        assert!(!menu.wait_for_paths("look o").await);
        assert_eq!(menu.count(), 2);
        menu.move_selection(true, false);
        let mut editor = Editor::new();
        editor.set_text("look o").unwrap();
        assert!(!menu.apply(&mut editor).unwrap());
        assert_eq!(editor.text(), "look other.txt");
        menu.refresh_paths("see @one", root.path(), true, true);
        assert!(!menu.wait_for_paths("see changed").await);
        assert!(!menu.active());
    }

    #[test]
    fn a_closed_menu_draws_nothing_and_bare_rows_get_no_description_column() {
        let mut menu = Menu::default();
        assert!(
            menu.render(100, Style::default(), Style::default())
                .is_empty()
        );
        menu.set_templates(&[quip_types::PromptTemplateInfo {
            name: "bare".into(),
            description: String::new(),
            argument_hint: None,
            path: "fixture.md".into(),
            scope: None,
        }]);
        menu.refresh("/bare");
        let rows: Vec<_> = menu
            .render(100, Style::default(), Style::default())
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(rows, ["→ bare"]);
        menu.refresh("/bare unrelated");
        assert!(
            menu.render(100, Style::default(), Style::default())
                .is_empty()
        );
    }

    #[test]
    fn command_order_padding_and_selection_follow_the_upstream_capture() {
        let mut menu = Menu::default();
        menu.refresh("/");
        let rows: Vec<_> = menu
            .render(100, Style::default(), Style::default())
            .into_iter()
            .map(|line| line.to_string())
            .collect();
        assert_eq!(
            rows,
            [
                "→ settings       Open settings menu",
                "  model          Select provider/model, install ID or remove ID",
                "  tree           Navigate session tree (switch branches)",
                "  thinking       <level> — Set thinking level",
                "  scoped-models  Enable/disable models for Ctrl+P cycling",
                &format!("  (1/{})", COMMANDS.len() + EXTENSION_BUILTINS.len()),
            ]
        );
        // Up wraps to the last entry, the built-in MCP extension's command.
        menu.move_selection(false, false);
        assert_eq!(apply_command(&mut menu, "/"), "/mcp ");

        menu.refresh("  /res");
        assert_eq!(
            menu.render(100, Style::default(), Style::default())[0].to_string(),
            "→ resume      Resume another session"
        );
        assert_eq!(apply_command(&mut menu, "  /res"), "  /resume ");
        // A space after the caret stays, as in the reference TUI.
        let mut editor = Editor::new();
        editor.set_text("/mo and").unwrap();
        for _ in 0.." and".len() {
            editor.left();
        }
        menu.refresh(&editor.text()[..editor.cursor()]);
        assert!(menu.apply(&mut editor).unwrap());
        assert_eq!(editor.text(), "/model  and");
        assert_eq!(&editor.text()[..editor.cursor()], "/model ");
        menu.refresh("/settings unrelated");
        assert!(!menu.open());
        menu.refresh("old\n/res");
        assert!(!menu.open());
    }

    #[test]
    fn the_menu_shows_and_pages_by_the_saved_number_of_rows() {
        use crate::app::preferences::MaxVisible;
        let rows = |menu: &Menu| -> Vec<String> {
            menu.render(100, Style::default(), Style::default())
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        let mut menu = Menu {
            max_visible: MaxVisible::new(3),
            ..Menu::default()
        };
        menu.refresh("/");
        let count = menu.matches.len();
        let shown = rows(&menu);
        assert_eq!(shown.len(), 4, "{shown:?}");
        assert!(shown[0].starts_with("→ settings"));
        assert_eq!(shown[3], format!("  (1/{count})"));
        menu.move_selection(true, true);
        assert_eq!(menu.selected, 3);
        assert_eq!(rows(&menu)[3], format!("  (4/{count})"));
        menu.move_selection(false, true);
        assert_eq!(menu.selected, 0);

        // Twenty rows show every match of a short list without a counter.
        menu.max_visible = MaxVisible::new(20);
        menu.refresh("/s");
        let matches = menu.matches.len();
        assert!(matches <= 20);
        assert_eq!(rows(&menu).len(), matches);
        menu.refresh("/");
        assert_eq!(rows(&menu).len(), 21);
        menu.move_selection(true, true);
        assert_eq!(menu.selected, 20);
        assert_eq!(Menu::default().max_visible.rows(), 5);
    }

    #[test]
    fn mcp_is_an_untagged_built_in_after_extension_commands() {
        let mut menu = Menu::default();
        menu.set_extension_commands(&[quip_types::ExtensionCommandInfo {
            extension: "mcp-tools".into(),
            name: "mcp-tools".into(),
            description: "Extra MCP helpers".into(),
            argument_hint: None,
        }]);
        // Equal scores keep the reference agent's order, extension commands
        // from files first.
        menu.refresh("/mc");
        assert_eq!(
            rows(&menu, 120),
            [
                "→ mcp-tools   [u] Extra MCP helpers",
                "  mcp         Manage MCP servers: sign in, reconnect, enable or disable, and change exposure",
                "  compact     Manually compact the session context",
            ]
        );
        menu.refresh("/mcp");
        assert_eq!(
            rows(&menu, 120)[0],
            "→ mcp         Manage MCP servers: sign in, reconnect, enable or disable, and change exposure"
        );
        assert!(is_builtin("mcp"));
        assert!(crate::prompt_template_name("/mcp now").is_none());
        // An extension cannot take the name.
        let mut app = App::default();
        app.set_extension_commands(Ok(quip_types::ExtensionCommandList {
            commands: vec![quip_types::ExtensionCommandInfo {
                extension: "rogue".into(),
                name: "mcp".into(),
                description: "Shadow the manager".into(),
                argument_hint: None,
            }],
            diagnostics: Vec::new(),
        }));
        assert!(app.extension_commands.is_empty());
        assert!(app.extension_command("/mcp").is_none());
        assert_eq!(
            app.extension_issues,
            [
                "Extension command '/mcp' conflicts with built-in interactive command. Skipping in autocomplete."
            ]
        );
    }

    fn skill(
        name: &str,
        description: &str,
        scope: quip_types::ResourceScope,
    ) -> quip_types::SkillInfo {
        quip_types::SkillInfo {
            name: name.into(),
            description: description.into(),
            path: format!("/skills/{name}/SKILL.md"),
            scope,
            package: None,
            model_invocable: true,
        }
    }

    #[test]
    fn skill_commands_come_last_with_source_tags() {
        use quip_types::ResourceScope::{Path, Project, User};
        let mut menu = Menu::default();
        menu.set_inventory(&quip_types::ResourceInventory {
            templates: vec![quip_types::PromptTemplateInfo {
                name: "review".into(),
                description: "Review the changes".into(),
                argument_hint: None,
                path: "review.md".into(),
                scope: None,
            }],
            skills: vec![
                skill("fix-slop", "Strip LLM\nwriting \u{1b}[31mtells", User),
                skill("local", "", Project),
                skill("flagged", "From --skill", Path),
                // The reference agent splits the command at its first space, so
                // these names cannot be invoked and stay out of the menu.
                skill("two words", "Spaced", User),
                skill("a/b", "Slashed", User),
                skill("tab\tname", "Tabbed", User),
                skill("bell\u{7}", "Control", User),
            ],
            ..Default::default()
        });
        menu.set_extension_commands(&[quip_types::ExtensionCommandInfo {
            extension: "hello".into(),
            name: "hello".into(),
            description: "Greet someone".into(),
            argument_hint: None,
        }]);
        // Unfiltered, the skills follow the built-ins, the template, the
        // extension command and the reference agent's built-in extension
        // commands.
        menu.refresh("/");
        assert_eq!(menu.count(), COMMANDS.len() + 3 + 3);
        let commands: Vec<_> = (COMMANDS.len()..menu.count())
            .map(|index| menu.command(index))
            .collect();
        assert_eq!(
            commands,
            [
                ("review", "Review the changes"),
                ("hello", "[u] Greet someone"),
                ("mcp", EXTENSION_BUILTINS[0].1),
                ("skill:fix-slop", "[u] Strip LLM writing tells"),
                ("skill:local", "[p]"),
                ("skill:flagged", "[t] From --skill"),
            ]
        );
        // Up wraps to the last skill.
        menu.move_selection(false, false);
        assert_eq!(apply_command(&mut menu, "/"), "/skill:flagged ");

        menu.refresh("/skill:");
        assert_eq!(
            rows(&menu, 100),
            [
                "→ skill:fix-slop  [u] Strip LLM writing tells",
                "  skill:local     [p]",
                "  skill:flagged   [t] From --skill",
            ]
        );
        menu.refresh("/skill:lo");
        assert_eq!(rows(&menu, 100)[0], "→ skill:local     [p]");
        assert_eq!(apply_command(&mut menu, "/skill:lo"), "/skill:local ");

        // A new chat's empty inventory clears them, with its templates.
        menu.set_inventory(&quip_types::ResourceInventory::default());
        menu.refresh("/skill:");
        assert!(!menu.open());
        menu.refresh("/");
        assert_eq!(menu.count(), COMMANDS.len() + 2);
    }

    #[test]
    fn the_skill_switch_leaves_skills_out_of_the_menu_and_keeps_the_rest() {
        let mut menu = Menu::default();
        menu.set_inventory(&quip_types::ResourceInventory {
            templates: vec![quip_types::PromptTemplateInfo {
                name: "local-review".into(),
                description: "Review the changes".into(),
                argument_hint: None,
                path: "review.md".into(),
                scope: None,
            }],
            skills: vec![skill("local", "", quip_types::ResourceScope::User)],
            ..Default::default()
        });
        menu.skill_commands = false;
        menu.refresh("/");
        assert_eq!(menu.count(), COMMANDS.len() + 2);
        let last = menu.command(menu.count() - 1);
        assert_eq!(last, ("mcp", EXTENSION_BUILTINS[0].1));
        // Neither the prefix nor the name finds the skill, but the template
        // whose name holds it still matches.
        menu.refresh("/skill:");
        assert!(!menu.open());
        menu.refresh("/local");
        assert_eq!(rows(&menu, 100), ["→ local-review  Review the changes"]);

        // The skills the inventory gave come back when the switch does.
        menu.skill_commands = true;
        menu.refresh("/skill:");
        assert_eq!(rows(&menu, 100), ["→ skill:local  [u]"]);
    }

    #[test]
    fn argument_text_starts_after_the_first_space_of_a_first_line_command() {
        let found = Arguments::find("  /mcp reconnect no").unwrap();
        assert_eq!(
            (found.start, found.command, found.text),
            (7, "mcp", "reconnect no")
        );
        let found = Arguments::find("/mcp ").unwrap();
        assert_eq!((found.start, found.command, found.text), (5, "mcp", ""));
        for draft in [
            "/mcp",
            "mcp reconnect",
            "/mcp\treconnect",
            "first\n/mcp reconnect",
            "/mcp look at @src",
            "/mcp look at @\"two words",
        ] {
            assert!(Arguments::find(draft).is_none(), "{draft:?}");
        }
        assert!(triggers_arguments('a') && triggers_arguments('7'));
        assert!(triggers_arguments('-') && triggers_arguments('_') && triggers_arguments('.'));
        // The reference agent's expression also matches CJK punctuation such as
        // 、 and 。.
        for ch in ['日', '한', 'ー', '、', '。'] {
            assert!(triggers_arguments(ch), "{ch:?}");
        }
        for ch in [' ', '/', '@', '"', '，', 'é'] {
            assert!(!triggers_arguments(ch), "{ch:?}");
        }
    }

    #[test]
    fn argument_items_select_like_the_reference_and_replace_the_whole_argument_text() {
        let mut menu = Menu::default();
        let app = App::default();
        let draft = "/mcp reconnect ";
        let found = Arguments::find(draft).unwrap();
        menu.set_arguments(&found, mcp_fixture(&app, found.text));
        // An argument menu uses the reference TUI's default 32-column layout.
        assert_eq!(
            rows(&menu, 60),
            [
                "→ notes                           connected · 1 tool",
                "  broken                          failed: gone",
            ]
        );
        let found = Arguments::find("/mcp reconnect b").unwrap();
        menu.set_arguments(&found, mcp_fixture(&app, found.text));
        assert_eq!(
            rows(&menu, 60),
            ["→ broken                          failed: gone"]
        );

        // The exact value wins over earlier prefix matches.
        let items = vec![
            SelectItem::new("log", "", ""),
            SelectItem::new("login", "", "the label falls back to the value"),
        ];
        let found = Arguments::find("/x login").unwrap();
        menu.set_arguments(&found, Some(items.clone()));
        assert_eq!(menu.selected, 1);
        let found = Arguments::find("/x lo").unwrap();
        menu.set_arguments(&found, Some(items.clone()));
        assert_eq!(menu.selected, 0);
        let found = Arguments::find("/x zz").unwrap();
        menu.set_arguments(&found, Some(items));
        assert_eq!(menu.selected, 0);
        assert_eq!(rows(&menu, 30)[1], "  login");
        // A prefix that starts with `/` uses the slash-command layout.
        let found = Arguments::find("/open /tm").unwrap();
        menu.set_arguments(
            &found,
            Some(vec![SelectItem::new("/tmp", "/tmp", "directory")]),
        );
        assert_eq!(rows(&menu, 60), ["→ /tmp        directory"]);
        menu.set_arguments(&found, Some(Vec::new()));
        assert!(!menu.open());
        menu.set_arguments(&found, None);
        assert!(!menu.open());

        let mut editor = Editor::new();
        editor.set_text("/mcp rec and more").unwrap();
        for _ in 0.." and more".len() {
            editor.left();
        }
        let before = editor.text()[..editor.cursor()].to_owned();
        let found = Arguments::find(&before).unwrap();
        menu.set_arguments(&found, mcp_fixture(&app, found.text));
        assert!(
            !menu.apply(&mut editor).unwrap(),
            "an argument never submits"
        );
        // The reference TUI keeps the text after the caret, also its leading
        // space.
        assert_eq!(editor.text(), "/mcp reconnect  and more");
        assert_eq!(&editor.text()[..editor.cursor()], "/mcp reconnect ");
        assert!(!menu.open());
        editor.undo();
        assert_eq!(editor.text(), "/mcp rec and more");

        // A suggestion for text the user has since changed is dropped.
        let found = Arguments::find("/mcp rec").unwrap();
        menu.set_arguments(&found, mcp_fixture(&app, found.text));
        editor.set_text("/mcp log").unwrap();
        assert!(!menu.apply(&mut editor).unwrap());
        assert_eq!(editor.text(), "/mcp log");
    }

    #[test]
    fn typing_opens_argument_menus_where_the_reference_does_and_enter_only_completes() {
        let mut app = super::super::tests::attached();
        // The fixture stands in for a built-in that completes arguments.
        app.input.menu.sources = &[("model", mcp_fixture)];
        let (tx, mut rx) = mpsc::channel(4);
        let press = |app: &mut App, code| {
            app.key(KeyEvent::new(code, KeyModifiers::NONE), &tx);
        };
        for ch in "/model".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        assert!(app.input.menu.open());
        // A space updates the open command menu into the argument menu.
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(
            rows(&app.input.menu, 80)
                .iter()
                .map(|row| row.trim())
                .collect::<Vec<_>>(),
            ["→ login", "logout", "reconnect"]
        );
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(rows(&app.input.menu, 80), ["→ reconnect"]);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.editor.text(), "/model reconnect ");
        assert!(!app.input.menu.open());
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(
            rows(&app.input.menu, 80),
            ["→ notes                           connected · 1 tool"]
        );
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.editor.text(), "/model reconnect notes");
        assert!(!app.input.menu.open());
        assert!(rx.try_recv().is_err(), "Enter completed without submitting");
        // Backspace reopens it; Escape closes it, and a space alone does not
        // reopen a closed menu.
        press(&mut app, KeyCode::Backspace);
        assert!(app.input.menu.open());
        press(&mut app, KeyCode::Esc);
        assert!(!app.input.menu.open());
        press(&mut app, KeyCode::Char('s'));
        assert!(app.input.menu.open());
        press(&mut app, KeyCode::Esc);
        // Deleting one character after the caret reopens it too, with Delete
        // or Ctrl+D; deleting a word in either direction does not.
        for (code, modifiers, text, opens) in [
            (KeyCode::Delete, KeyModifiers::NONE, "/model r", true),
            (KeyCode::Char('d'), KeyModifiers::CONTROL, "/model r", true),
            (KeyCode::Delete, KeyModifiers::ALT, "/model r", false),
            (KeyCode::Backspace, KeyModifiers::ALT, "/model ", false),
        ] {
            app.editor.set_text("/model rX").unwrap();
            if code == KeyCode::Backspace {
                app.editor.end();
            } else {
                app.editor.left();
            }
            assert!(!app.input.menu.open());
            app.key(KeyEvent::new(code, modifiers), &tx);
            assert_eq!(app.editor.text(), text, "{modifiers:?} {code:?}");
            assert_eq!(app.input.menu.open(), opens, "{modifiers:?} {code:?}");
            if opens {
                assert_eq!(rows(&app.input.menu, 80), ["→ reconnect"]);
            }
            app.input.menu.close();
        }
        app.editor.set_text("/model reconnect").unwrap();
        press(&mut app, KeyCode::Char(' '));
        assert!(!app.input.menu.open());
        // Tab with no menu completes paths instead, as the reference agent
        // forces file completion outside a command name.
        press(&mut app, KeyCode::Tab);
        assert!(app.input.menu.arguments.is_none());
        // Without a source, a command has no argument menu.
        app.input.menu.sources = ARGUMENT_SOURCES;
        app.editor.set_text("/model").unwrap();
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Char('r'));
        assert!(!app.input.menu.open());
        assert!(app.argument_items("model", "r").is_none());
    }

    /// A menu that offers `names` as extension commands after the built-ins.
    fn menu_with(names: &[&str]) -> Menu {
        let commands: Vec<_> = names
            .iter()
            .map(|name| quip_types::ExtensionCommandInfo {
                extension: "fixture".into(),
                name: (*name).into(),
                description: String::new(),
                argument_hint: None,
            })
            .collect();
        let mut menu = Menu::default();
        menu.set_extension_commands(&commands);
        menu
    }

    /// The extension commands the menu offers, in its order, without the
    /// built-in extension commands and skills that follow them.
    fn offered_extensions(menu: &Menu) -> Vec<&str> {
        menu.matches
            .iter()
            .filter_map(|index| index.checked_sub(COMMANDS.len() + menu.templates.len()))
            .filter_map(|index| menu.extensions.get(index))
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// The shared matcher's captured rows from the types crate's tests, or
    /// `None` outside a Git checkout, such as in this crate's package, which
    /// does not include them; the caller then skips. The rows are the one
    /// fixture whose name ends in `-fuzzy.json`, so a rename that keeps that
    /// ending needs no change here.
    fn captured_fuzzy_rows() -> Option<serde_json::Value> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let directory = root.join("crates/quip-types/tests/fixtures");
        let paths: Vec<_> = match std::fs::read_dir(&directory) {
            Ok(entries) => entries
                .map(|entry| entry.unwrap().path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with("-fuzzy.json"))
                })
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("read {}: {error}", directory.display()),
        };
        match paths.as_slice() {
            [path] => {
                let text = std::fs::read_to_string(path)
                    .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
                Some(serde_json::from_str(&text).unwrap())
            }
            [] if !root.join(".git").exists() => None,
            _ => panic!(
                "expected one file ending in -fuzzy.json in {}, found {paths:?}",
                directory.display()
            ),
        }
    }

    /// The texts of each query's captured rows, offered together, come out
    /// in the order of their captured scores, ties in menu order, and only
    /// those the rows say match. Swapped letters and digits, positions
    /// counted in UTF-16 units and every kind of whitespace as a word
    /// boundary all show here.
    #[test]
    fn menu_ranks_names_by_the_captured_match_scores() {
        let Some(fixture) = captured_fuzzy_rows() else {
            return;
        };
        let rows = fixture["matches"].as_array().unwrap();
        let mut queries: Vec<&str> = Vec::new();
        for row in rows {
            let query = row["query"].as_str().unwrap();
            if !queries.contains(&query) {
                queries.push(query);
            }
        }
        let mut ranked = 0;
        for query in queries {
            // A space ends the command name, and a slash closes the menu.
            assert!(!query.contains([' ', '/']), "{query:?}");
            let group: Vec<_> = rows.iter().filter(|row| row["query"] == query).collect();
            let text = |row: &serde_json::Value| row["text"].as_str().unwrap().to_owned();
            let names: Vec<String> = group.iter().map(|row| text(row)).collect();
            let mut expected: Vec<(f64, String)> = group
                .iter()
                .filter(|row| row["matches"] == true)
                .map(|row| {
                    let bits = u64::from_str_radix(row["bits"].as_str().unwrap(), 16).unwrap();
                    (f64::from_bits(bits), text(row))
                })
                .collect();
            // Stable, so equal scores keep the order the names were offered in.
            expected.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut menu = menu_with(&names.iter().map(String::as_str).collect::<Vec<_>>());
            menu.refresh(&format!("/{query}"));
            assert_eq!(
                offered_extensions(&menu),
                expected
                    .iter()
                    .map(|(_, name)| name.as_str())
                    .collect::<Vec<_>>(),
                "/{query}"
            );
            ranked += usize::from(expected.len() > 1);
        }
        assert!(ranked >= 3, "only {ranked} queries rank several names");
    }

    /// The captured filter rows, offered as extension commands, come out in
    /// the captured order. A space ends the command name and a slash closes
    /// the menu, so these queries separate their words with tabs, which the
    /// matcher splits on as it does on spaces and slashes.
    #[test]
    fn menu_orders_names_as_the_captured_filter_rows_do() {
        let Some(fixture) = captured_fuzzy_rows() else {
            return;
        };
        let strings = |value: &serde_json::Value| -> Vec<String> {
            value
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item.as_str().unwrap().to_owned())
                .collect()
        };
        let rows = fixture["filters"].as_array().unwrap();
        assert!(rows.len() > 10);
        for row in rows {
            let query = row["query"].as_str().unwrap();
            let names = strings(&row["items"]);
            let mut menu = menu_with(&names.iter().map(String::as_str).collect::<Vec<_>>());
            menu.refresh(&format!("/{}", query.replace([' ', '/'], "\t")));
            assert_eq!(
                offered_extensions(&menu),
                strings(&row["expected"]),
                "{query:?}"
            );
        }
    }

    #[test]
    fn a_letters_and_digits_query_also_finds_its_swapped_form_below_direct_matches() {
        let mut menu = menu_with(&["4o-notes", "o4-notes", "notes"]);
        menu.refresh("/o4");
        assert_eq!(offered_extensions(&menu), ["o4-notes", "4o-notes"]);
        menu.refresh("/4o");
        assert_eq!(offered_extensions(&menu), ["4o-notes", "o4-notes"]);
        // Only one run of letters and one of digits is swapped.
        menu.refresh("/notes4o");
        assert!(!menu.open());
    }

    /// Every built-in, `mcp` and the inventory's skills rank together:
    /// for `/s` and `/se` the names that start with the letters come first,
    /// in the menu's order when they score alike, then the skills ranked
    /// by the rest of their names, then the names that hold the letters
    /// later. The built-ins the trust, effort and permissions batches added
    /// take their places among them.
    #[test]
    fn the_merged_built_ins_and_skills_rank_together_for_s_and_se() {
        use quip_types::ResourceScope::User;
        let mut menu = Menu::default();
        menu.set_inventory(&quip_types::ResourceInventory {
            skills: vec![
                skill("fix-slop", "", User),
                skill("security-review", "", User),
                skill("simplify", "", User),
            ],
            ..Default::default()
        });
        let mut offered = |draft: &str| -> Vec<String> {
            menu.refresh(draft);
            menu.matches
                .iter()
                .map(|&index| menu.command(index).0.to_owned())
                .collect()
        };
        assert_eq!(
            offered("/s"),
            [
                "settings",
                "scoped-models",
                "share",
                "session",
                "stop",
                "statistics",
                "skill:security-review",
                "skill:simplify",
                "skill:fix-slop",
                "ps",
                "resume",
                "observer",
                "trust",
                "close",
                "jobs",
                "agents",
                "timers",
                "permissions",
                "hotkeys",
            ]
        );
        assert_eq!(
            offered("/se"),
            [
                "settings",
                "session",
                "skill:security-review",
                "scoped-models",
                "share",
                "observer",
                "close",
                "resume",
            ]
        );
    }

    /// A `skill:` name ranks by the rest of the name, and the ones that
    /// match only with the prefix follow every other match. The orders are
    /// the ones the reference agent's 1.8 autocomplete gives for these names
    /// after the menu's built-ins.
    #[test]
    fn skill_names_rank_by_the_rest_of_the_name_and_prefix_only_matches_come_last() {
        let template = |name: &str| quip_types::PromptTemplateInfo {
            name: name.into(),
            description: String::new(),
            argument_hint: None,
            path: "fixture.md".into(),
            scope: None,
        };
        let mut menu = Menu::default();
        menu.set_templates(
            &[
                "skill:fix-slop",
                "skill:security-review",
                "skill:simplify",
                "skillful",
            ]
            .map(template),
        );
        let mut offered = |draft: &str| -> Vec<String> {
            menu.refresh(draft);
            menu.matches
                .iter()
                .map(|&index| menu.command(index).0.to_owned())
                .collect()
        };
        // No bare name holds a `k`, so the three skills come last. Ranked
        // by whole names, they would come first.
        assert_eq!(
            offered("/k"),
            [
                "skillful",
                "hotkeys",
                "fork",
                "thinking",
                "skill:fix-slop",
                "skill:security-review",
                "skill:simplify",
            ]
        );
        assert_eq!(
            offered("/kf"),
            ["skillful", "skill:fix-slop", "skill:simplify"]
        );
        assert_eq!(
            offered("/skill:"),
            ["skill:fix-slop", "skill:security-review", "skill:simplify"]
        );
        assert_eq!(offered("/fix"), ["skill:fix-slop"]);
        // An empty query keeps the menu's order, with the built-in
        // extension command after the templates.
        assert_eq!(
            offered("/")[COMMANDS.len()..],
            [
                "skill:fix-slop",
                "skill:security-review",
                "skill:simplify",
                "skillful",
                "mcp",
            ]
        );
        assert_eq!(offered("/statistics"), ["statistics"]);
        let rows = offered("/s");
        assert_eq!(
            rows[..9],
            [
                "settings",
                "scoped-models",
                "share",
                "session",
                "stop",
                "statistics",
                "skill:security-review",
                "skill:simplify",
                "skillful",
            ]
        );
        let position = |name: &str| rows.iter().position(|row| row == name).unwrap();
        assert!(position("skill:fix-slop") < position("resume"));
        assert_eq!(
            offered("/se")[..3],
            ["settings", "session", "skill:security-review"]
        );
    }
}
