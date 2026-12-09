//! Pi 1.8.0 command menu behavior and built-in command strings.
//! See ../PI-LICENSE for the upstream MIT notice.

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
    (
        "import",
        "Import a JSONL session, preserving its ID and working directory",
    ),
    (
        "share",
        "Share session via a Radius artifact or a GitHub gist",
    ),
    ("bug", "<description> — Report a bug to the Pi developers"),
    ("copy", "Copy last agent message to clipboard"),
    ("name", "Set session display name"),
    ("session", "Show session info and stats"),
    ("changelog", "Show changelog entries"),
    ("hotkeys", "Show all keyboard shortcuts"),
    ("fork", "Create a new fork from a previous user message"),
    (
        "clone",
        "Duplicate the current session at the current position",
    ),
    ("trust", "Save project trust decision for future sessions"),
    ("login", "<provider> — Configure provider authentication"),
    ("logout", "Remove provider authentication"),
    ("new", "Start a new session"),
    ("compact", "Manually compact the session context"),
    ("resume", "Resume another session"),
    (
        "reload",
        "Reload keybindings, extensions, skills, prompts, themes, and context files",
    ),
    ("quit", "Quit Pi"),
    ("rename", "Rename the current chat"),
    (
        "qwen-settings",
        "Shared Qwen model, memory, browser, prompt, and skill settings",
    ),
    ("pi-settings", "Pi appearance and session preferences"),
    ("goal", "Start, inspect, or control a persistent goal"),
    ("agents", "Inspect coordinated agents and their mail"),
];

pub(crate) fn is_builtin(name: &str) -> bool {
    COMMANDS.iter().any(|(command, _)| *command == name)
        || matches!(name, "help" | "pause" | "run-resume" | "older" | "latest")
}

#[derive(Default)]
pub(super) struct Menu {
    start: usize,
    matches: Vec<usize>,
    selected: usize,
    templates: Vec<(String, String)>,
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
                let description = crate::transcript::safe_text(&template.description);
                let hint = template
                    .argument_hint
                    .as_deref()
                    .map(crate::transcript::safe_text);
                let description = match hint.filter(|hint| !hint.is_empty()) {
                    Some(hint) if !description.is_empty() => format!("{hint} — {description}"),
                    Some(hint) => hint,
                    None => description,
                };
                (
                    template.name.clone(),
                    description.split_whitespace().collect::<Vec<_>>().join(" "),
                )
            })
            .collect();
    }

    fn item(&self, index: usize) -> (&str, &str) {
        if let Some(command) = COMMANDS.get(index) {
            *command
        } else {
            let (name, desc) = &self.templates[index - COMMANDS.len()];
            (name, desc)
        }
    }

    pub(super) fn refresh(&mut self, before_cursor: &str) {
        let trimmed = before_cursor.trim_start();
        let Some(prefix) = trimmed.strip_prefix('/').filter(|prefix| {
            prefix.len() <= 255 && !before_cursor.contains('\n') && !prefix.contains([' ', '/'])
        }) else {
            self.close();
            return;
        };
        self.start = before_cursor.len() - trimmed.len();
        let needle = prefix.to_lowercase();
        let mut ranked: Vec<_> = (0..COMMANDS.len() + self.templates.len())
            .filter_map(|index| {
                match_score(&needle, &self.item(index).0.to_lowercase()).map(|score| (score, index))
            })
            .collect();
        ranked.sort_unstable();
        self.matches = ranked.into_iter().map(|(_, index)| index).collect();
        self.selected = 0;
    }

    pub(super) fn open(&self) -> bool {
        !self.matches.is_empty()
    }

    pub(super) fn close(&mut self) {
        self.matches.clear();
        self.selected = 0;
    }

    pub(super) fn move_selection(&mut self, down: bool, page: bool) {
        let count = self.matches.len();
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

    pub(super) fn take_selection(&mut self) -> Option<(usize, String)> {
        let index = self.matches.get(self.selected).copied()?;
        self.close();
        Some((self.start, self.item(index).0.to_owned()))
    }

    pub(super) fn render(&self, width: u16, accent: Style, muted: Style) -> Vec<Line<'static>> {
        let width = usize::from(width);
        let column = self
            .matches
            .iter()
            .map(|&index| self.item(index).0.width() + 2)
            .max()
            .unwrap_or_default()
            .clamp(12, 32)
            .min(width.saturating_sub(6).max(1));
        let first = self
            .selected
            .saturating_sub(VISIBLE_ITEMS / 2)
            .min(self.matches.len().saturating_sub(VISIBLE_ITEMS));
        let mut rows: Vec<_> = self
            .matches
            .iter()
            .enumerate()
            .skip(first)
            .take(VISIBLE_ITEMS)
            .map(|(row, index)| {
                let (name, description) = self.item(*index);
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
        if self.matches.len() > VISIBLE_ITEMS {
            let hint = format!("  ({}/{})", self.selected + 1, self.matches.len());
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
        assert_eq!(menu.take_selection(), Some((0, "Review-λ".into())));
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
                "  (1/29)",
            ]
        );
        menu.move_selection(false, false);
        assert_eq!(menu.take_selection(), Some((0, "agents".into())));

        menu.refresh("  /res");
        assert_eq!(
            menu.render(100, Style::default(), Style::default())[0].to_string(),
            "→ resume      Resume another session"
        );
        assert_eq!(menu.take_selection(), Some((2, "resume".into())));
        menu.refresh("/settings unrelated");
        assert!(!menu.open());
        menu.refresh("old\n/res");
        assert!(!menu.open());
    }
}
