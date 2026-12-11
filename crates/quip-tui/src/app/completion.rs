//! Pi 1.8.0 command menu behavior and built-in command strings.
//! See ../PI-LICENSE for the upstream MIT notice.

mod paths;

use crate::editor::{EditError, Editor};
use quip_types::fuzzy::fuzzy_filter;
use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const VISIBLE_ITEMS: usize = 5;

pub(super) const COMMANDS: &[(&str, &str)] = &[
    ("settings", "Open settings menu"),
    (
        "model",
        "<provider/model> — Select model (opens selector UI)",
    ),
    ("tree", "Navigate session tree (switch branches)"),
    ("thinking", "<level> — Set thinking level"),
    ("scoped-models", "Enable/disable models for Ctrl+P cycling"),
    (
        "export",
        "Export session (HTML default, or specify path: .html/.jsonl)",
    ),
    ("import", "Import a Quip or Pi JSONL session as a new chat"),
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
    ("login", "Explain how Quip configures endpoint credentials"),
    ("logout", "Explain how to remove endpoint credentials"),
    ("new", "Start a new session"),
    ("compact", "Manually compact the session context"),
    ("resume", "Resume another session"),
    (
        "reload",
        "Reload keybindings, extensions, skills, prompts, themes, and context files",
    ),
    ("quit", "Quit Quip"),
    ("rename", "Rename the current chat"),
    (
        "delete",
        "Delete (archive) the current chat after a y/N confirmation",
    ),
    (
        "qwen-settings",
        "Shared Qwen model, memory, browser, prompt, and skill settings",
    ),
    ("pi-settings", "Alias for /appearance"),
    ("appearance", "Change transcript display preferences"),
    ("goal", "Start, inspect, or control a persistent goal"),
    ("agents", "List, message and control coordinated agents"),
    (
        "jobs",
        "[kill <job-id>] — List background commands, or stop one",
    ),
    (
        "reconcile",
        "[tool-id] succeeded|failed — Record what a tool call with an unknown outcome did",
    ),
    (
        "effort",
        "<level> — Set reasoning effort (opens the /model panel)",
    ),
    (
        "permissions",
        "<full|no-shell|read-only> — Set agent permissions (opens selector UI)",
    ),
];

pub(crate) fn is_builtin(name: &str) -> bool {
    COMMANDS.iter().any(|(command, _)| *command == name)
        || matches!(name, "help" | "pause" | "run-resume" | "older" | "latest")
        // Hidden too: a rarely needed recovery command that the recovery
        // messages name instead of the menu.
        || name == "env"
}

#[derive(Default)]
pub(super) struct Menu {
    start: usize,
    matches: Vec<usize>,
    selected: usize,
    templates: Vec<(String, String)>,
    extensions: Vec<(String, String)>,
    paths: Option<paths::Search>,
}

/// Pi joins an argument hint and a description with an em dash.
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

    /// Extension commands follow built-ins and templates, as in Pi. The caller
    /// has already removed names that collide with built-ins. Pi tags commands
    /// from user-scope extensions `[u]` and shows no argument hint for them;
    /// every Quip extension comes from the user's global settings.
    pub(super) fn set_extension_commands(&mut self, commands: &[quip_types::ExtensionCommandInfo]) {
        self.close();
        self.extensions = commands
            .iter()
            .map(|command| {
                let description = describe(&command.description, None);
                let description = if description.is_empty() {
                    "[u]".to_owned()
                } else {
                    format!("[u] {description}")
                };
                (command.name.clone(), description)
            })
            .collect();
    }

    fn command(&self, index: usize) -> (&str, &str) {
        if let Some(command) = COMMANDS.get(index) {
            return *command;
        }
        let index = index - COMMANDS.len();
        let (name, desc) = match self.templates.get(index) {
            Some(template) => template,
            None => &self.extensions[index - self.templates.len()],
        };
        (name, desc)
    }

    /// Offers the commands whose names match the text after a leading slash,
    /// best first, through the shared fuzzy matcher: a name matches when every
    /// whitespace-separated token appears in it in order, ignoring case. Equal
    /// scores keep the menu's order of built-ins, templates, then extension
    /// commands, and an empty query lists them all in that order.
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
        let count = COMMANDS.len() + self.templates.len() + self.extensions.len();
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
        search.column = items
            .iter()
            .map(|item| item.label.width() + 2)
            .max()
            .unwrap_or_default();
        search.items = items;
        search.insert_single && search.items.len() == 1
    }

    pub(super) fn forced_paths(&self) -> bool {
        self.paths.as_ref().is_some_and(|search| search.forced)
    }

    fn count(&self) -> usize {
        self.paths
            .as_ref()
            .map_or(self.matches.len(), |search| search.items.len())
    }

    fn item(&self, row: usize) -> (&str, &str) {
        if let Some(search) = &self.paths {
            let item = &search.items[row];
            (&item.label, &item.description)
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
            (true, true) => (self.selected + VISIBLE_ITEMS).min(count - 1),
            (false, true) => self.selected.saturating_sub(VISIBLE_ITEMS),
        };
    }

    /// Enter submits command names. Accepting a path keeps editing the draft.
    pub(super) fn apply(&mut self, editor: &mut Editor) -> Result<bool, EditError> {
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
        let value = format!("/{} ", self.command(index).0);
        self.close();
        editor.complete(self.start, &value, false, false)?;
        Ok(true)
    }

    pub(super) fn render(&self, width: u16, accent: Style, muted: Style) -> Vec<Line<'static>> {
        let width = usize::from(width);
        let count = self.count();
        let column = self
            .paths
            .as_ref()
            .map_or_else(
                || {
                    (0..count)
                        .map(|row| self.item(row).0.width() + 2)
                        .max()
                        .unwrap_or_default()
                },
                |search| search.column,
            )
            .clamp(12, 32)
            .min(width.saturating_sub(6).max(1));
        let first = self
            .selected
            .saturating_sub(VISIBLE_ITEMS / 2)
            .min(count.saturating_sub(VISIBLE_ITEMS));
        let mut rows: Vec<_> = (0..count)
            .skip(first)
            .take(VISIBLE_ITEMS)
            .map(|row| {
                let (name, description) = self.item(row);
                let selected = row == self.selected;
                let indent = if selected { "→ " } else { "  " };
                let show_description = width > 40 && width.saturating_sub(column + 4) > 10;
                let max_name = if show_description {
                    column.saturating_sub(2).max(1)
                } else {
                    width.saturating_sub(4)
                };
                let name = truncate(name, max_name);
                let title = truncate(&format!("{indent}{name}"), width);
                let padding = " ".repeat(column.saturating_sub(name.width()));
                let description = if show_description {
                    truncate(
                        &format!("{padding}{description}"),
                        width.saturating_sub(title.width() + 2),
                    )
                } else {
                    String::new()
                };
                if selected {
                    Line::styled(format!("{title}{description}"), accent)
                } else {
                    Line::from(vec![Span::raw(title), Span::styled(description, muted)])
                }
            })
            .collect();
        if count > VISIBLE_ITEMS {
            let hint = format!("  ({}/{})", self.selected + 1, count);
            rows.push(Line::styled(truncate(&hint, width), muted));
        }
        rows
    }
}

fn truncate(text: &str, width: usize) -> String {
    let mut cells = 0;
    text.graphemes(true)
        .take_while(|grapheme| {
            cells += grapheme.width();
            cells <= width
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply_command(menu: &mut Menu, draft: &str) -> String {
        let mut editor = Editor::new();
        editor.set_text(draft).unwrap();
        assert!(menu.apply(&mut editor).unwrap());
        editor.take()
    }

    #[test]
    fn template_menu_describes_arguments_and_preserves_built_ins() {
        let template = |name: &str| quip_types::PromptTemplateInfo {
            name: name.into(),
            description: "Review the changes".into(),
            argument_hint: Some("<branch>".into()),
            path: "fixture.md".into(),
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
    fn extension_commands_follow_templates_with_pi_user_scope_tags() {
        let mut menu = Menu::default();
        menu.set_templates(&[quip_types::PromptTemplateInfo {
            name: "hello-template".into(),
            description: "Expand a greeting".into(),
            argument_hint: None,
            path: "fixture.md".into(),
        }]);
        menu.set_extension_commands(&[quip_types::ExtensionCommandInfo {
            extension: "hello".into(),
            name: "hello".into(),
            description: "Greet someone\nand show\u{1b}[31m a panel".into(),
            argument_hint: Some("[name]".into()),
        }]);
        // An exact name ranks first, as in Pi.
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
        // Unfiltered, extension commands follow built-ins and templates.
        menu.refresh("/");
        assert_eq!(menu.count(), COMMANDS.len() + 2);
        menu.move_selection(false, false);
        assert_eq!(apply_command(&mut menu, "/"), "/hello ");
        menu.refresh("/");
        menu.move_selection(false, false);
        menu.move_selection(false, false);
        assert_eq!(apply_command(&mut menu, "/"), "/hello-template ");
        menu.set_extension_commands(&[]);
        menu.refresh("/hello");
        assert_eq!(menu.count(), 1);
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
        assert_eq!(
            editor.text(),
            "line one\nreview @\"café notes/日本.txt\" END"
        );
        assert_eq!(&editor.text()[editor.cursor()..], "END");
        editor.undo();
        assert_eq!(editor.text(), "line one\nreview @\"café notes/日\" END");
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
    fn command_order_padding_and_selection_follow_the_pi_capture() {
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
                "  model          <provider/model> — Select model (opens selector UI)",
                "  tree           Navigate session tree (switch branches)",
                "  thinking       <level> — Set thinking level",
                "  scoped-models  Enable/disable models for Ctrl+P cycling",
                "  (1/35)",
            ]
        );
        menu.move_selection(false, false);
        assert_eq!(apply_command(&mut menu, "/"), "/permissions ");

        menu.refresh("  /res");
        assert_eq!(
            menu.render(100, Style::default(), Style::default())[0].to_string(),
            "→ resume      Resume another session"
        );
        assert_eq!(apply_command(&mut menu, "  /res"), "  /resume ");
        menu.refresh("/settings unrelated");
        assert!(!menu.open());
        menu.refresh("old\n/res");
        assert!(!menu.open());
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

    /// The extension commands the menu offers, in its order.
    fn offered_extensions(menu: &Menu) -> Vec<&str> {
        menu.matches
            .iter()
            .filter_map(|index| index.checked_sub(COMMANDS.len() + menu.templates.len()))
            .map(|index| menu.extensions[index].0.as_str())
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
        // An empty query keeps the menu's order.
        assert_eq!(
            offered("/")[COMMANDS.len()..],
            [
                "skill:fix-slop",
                "skill:security-review",
                "skill:simplify",
                "skillful",
            ]
        );
        let rows = offered("/s");
        assert_eq!(
            rows[..7],
            [
                "settings",
                "scoped-models",
                "share",
                "session",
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
