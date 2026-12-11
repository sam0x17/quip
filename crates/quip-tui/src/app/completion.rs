//! Pi 1.8.0 command menu behavior and built-in command strings.
//! See ../PI-LICENSE for the upstream MIT notice.

mod paths;

use crate::editor::{EditError, Editor};
use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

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
    ("pi-settings", "Pi appearance and session preferences"),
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
    /// Rows shown at once, which page keys move by.
    pub(super) max_visible: super::preferences::MaxVisible,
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

    pub(super) fn refresh(&mut self, before_cursor: &str) {
        self.close();
        let trimmed = before_cursor.trim_start();
        let Some(prefix) = trimmed.strip_prefix('/').filter(|prefix| {
            prefix.len() <= 255 && !before_cursor.contains('\n') && !prefix.contains([' ', '/'])
        }) else {
            return;
        };
        self.start = before_cursor.len() - trimmed.len();
        let needle = prefix.to_lowercase();
        let mut ranked: Vec<_> = (0..COMMANDS.len() + self.templates.len() + self.extensions.len())
            .filter_map(|index| {
                match_score(&needle, &self.command(index).0.to_lowercase())
                    .map(|score| (score, index))
            })
            .collect();
        ranked.sort_unstable();
        self.matches = ranked.into_iter().map(|(_, index)| index).collect();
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
            (true, true) => (self.selected + self.max_visible.rows()).min(count - 1),
            (false, true) => self.selected.saturating_sub(self.max_visible.rows()),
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
            .saturating_sub(self.max_visible.rows() / 2)
            .min(count.saturating_sub(self.max_visible.rows()));
        let mut rows: Vec<_> = (0..count)
            .skip(first)
            .take(self.max_visible.rows())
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
        if count > self.max_visible.rows() {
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

// Pi ranks both the first subsequence and each contiguous match.
// Integer tenths avoid floating-point ties.
pub(super) fn match_score(needle: &str, name: &str) -> Option<i64> {
    needle
        .split_whitespace()
        .map(|part| token_score(part, name))
        .sum()
}

fn token_score(needle: &str, name: &str) -> Option<i64> {
    let mut cursor = 0;
    let mut positions = Vec::new();
    for byte in needle.bytes() {
        let index = name.as_bytes()[cursor..]
            .iter()
            .position(|value| *value == byte)?
            + cursor;
        positions.push(index);
        cursor = index + 1;
    }
    let mut best = score_alignment(name, positions);
    for (index, _) in name.match_indices(needle) {
        best = best.min(score_alignment(name, index..index + needle.len()));
    }
    Some(best - if needle == name { 1000 } else { 0 })
}

fn score_alignment(name: &str, positions: impl IntoIterator<Item = usize>) -> i64 {
    let mut score = 0;
    let mut previous = -1;
    let mut consecutive = 0;
    for at in positions {
        let index = at as i64;
        let gap = index - previous - 1;
        if gap == 0 {
            consecutive += 1;
            score -= consecutive * 50;
        } else {
            consecutive = 0;
            if previous >= 0 {
                score += gap * 20;
            }
        }
        if at == 0 || b" -_./:".contains(&name.as_bytes()[at - 1]) {
            score -= 100;
        }
        score += index;
        previous = index;
    }
    score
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
}
