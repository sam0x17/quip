//! The upstream Theme submenus in `/settings` → Appearance (`settings-selector.js` `ThemeSubmenu`,
//! drawn as `settings-submenu.js` `SelectSubmenu` and the upstream TUI's `SettingsList`): choose one
//! theme, or one theme for a light terminal and one for a dark one, previewing the
//! highlighted theme as upstream does. The keys follow the keymap. Quip's `j`/`k` do not apply here.
//! The upstream MIT notice is the license file in this crate's `src` directory.

use crate::keymap::{Action::*, Keymap, order};
use crate::{
    app::dialog::{Columns, ListKey, SelectItem, SelectList, joined_lines, truncate},
    palette::role,
    theme::{Appearance, registry::SYSTEM, setting},
    transcript::text_lines,
};
#[cfg(test)]
use crossterm::event::KeyModifiers;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

#[cfg(test)]
mod tests;

/// The value of the single-mode row that switches to automatic mode.
const AUTOMATIC: &str = "/";
/// A submenu shows at most this many themes before it scrolls.
const VISIBLE_ITEMS: usize = 10;
/// `SettingsList` pads labels to the widest one, but to no more than this.
const LABEL_LIMIT: usize = 36;
const SYSTEM_DESCRIPTION: &str = "Theme created from your terminal's colors";
/// The automatic menu's rows: label, description, and the value shown for the last two.
const AUTOMATIC_ROWS: [(&str, &str, &str); 4] = [
    (
        "Light theme",
        "Theme to use in automatic mode when the terminal is light",
        "",
    ),
    (
        "Dark theme",
        "Theme to use in automatic mode when the terminal is dark",
        "",
    ),
    ("Apply", "Save and go back", "save and go back"),
    (
        "Change mode",
        "Switch to one theme for light and dark",
        "switch to single theme",
    ),
];
const APPLY: usize = 2;

/// What a key or click asks of the settings panel.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Stay,
    /// Leave the submenu without a choice.
    Cancel,
    /// Use this setting: one theme name, or `light/dark`.
    Choose(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Light,
    Dark,
}

impl Side {
    /// The automatic menu's row that opens this side's list.
    fn row(self) -> usize {
        match self {
            Self::Light => 0,
            Self::Dark => 1,
        }
    }
}

enum Screen {
    /// "Theme": `system`, `automatic`, then the other themes.
    Single(SelectList),
    /// "Automatic Theme", with its selected row.
    Automatic(usize),
    /// "Light Theme" or "Dark Theme", drawn below the automatic menu's heading.
    Side(Side, SelectList),
}

/// The upstream `ThemeSubmenu`, opened on a theme setting.
pub(super) struct Menu {
    /// Every theme the panel offers, `system` first.
    names: Vec<String>,
    /// The terminal's appearance, which decides the theme of a pair that "Change mode" keeps.
    terminal: Appearance,
    single: String,
    light: String,
    dark: String,
    screen: Screen,
    /// The setting upstream last passed to `onThemePreview`, or `None` before the first one.
    preview: Option<String>,
}

impl Menu {
    /// Open on `setting`, a theme name or `light/dark`. A pair opens the automatic menu, as
    /// the upstream `this.mode = autoTheme ? "automatic" : "single"`.
    pub(super) fn open(setting: &str, names: Vec<String>, terminal: Appearance) -> Self {
        let pair = setting::parse_auto(setting);
        let fixed = (pair.is_none() && !setting.contains('/')).then_some(setting);
        let (light, dark) = match pair {
            Some((light, dark)) => (light.to_owned(), dark.to_owned()),
            None => {
                let name = preferred(&names, fixed, SYSTEM);
                (name.clone(), name)
            }
        };
        let mut menu = Self {
            names,
            terminal,
            single: String::new(),
            light,
            dark,
            screen: Screen::Automatic(0),
            preview: None,
        };
        let active = menu.active_automatic().to_owned();
        let wanted = fixed.or(pair.map(|_| active.as_str()));
        menu.single = preferred(&menu.names, wanted, SYSTEM);
        if pair.is_none() {
            menu.screen = menu.single_screen();
        }
        menu
    }

    /// The setting to preview, once the highlight has moved.
    pub(super) fn preview(&self) -> Option<&str> {
        self.preview.as_deref()
    }

    #[cfg(test)]
    pub(super) fn key(&mut self, key: KeyEvent) -> Outcome {
        self.key_with(key, &Keymap::defaults(Default::default()))
    }

    pub(super) fn key_with(&mut self, key: KeyEvent, keymap: &Keymap) -> Outcome {
        let selection = keymap.first_match(order::SELECT, &key);
        let rows = AUTOMATIC_ROWS.len();
        let action = match &mut self.screen {
            Screen::Single(list) | Screen::Side(_, list) => {
                let before = list.selected_index();
                let action = list.key_with(key, keymap);
                // the upstream TUI's page keys report a change only when the highlight moves; Up and
                // Down always do, even round a list of one.
                let paged = matches!(selection, Some(TuiSelectPageUp | TuiSelectPageDown));
                if paged && list.selected_index() == before {
                    return Outcome::Stay;
                }
                action
            }
            Screen::Automatic(selected) => {
                match selection {
                    Some(TuiSelectCancel) => return Outcome::Cancel,
                    Some(TuiSelectUp) => *selected = selected.checked_sub(1).unwrap_or(rows - 1),
                    Some(TuiSelectDown) => *selected = (*selected + 1) % rows,
                    Some(TuiSelectPageUp) => *selected = selected.saturating_sub(rows),
                    Some(TuiSelectPageDown) => *selected = (*selected + rows).min(rows - 1),
                    Some(TuiSelectConfirm) => {
                        let row = *selected;
                        return self.activate(row);
                    }
                    None if key.code == KeyCode::Char(' ') && key.modifiers.is_empty() => {
                        let row = *selected;
                        return self.activate(row);
                    }
                    _ => {}
                }
                return Outcome::Stay;
            }
        };
        match action {
            ListKey::Ignored => Outcome::Stay,
            ListKey::Moved => {
                self.highlighted();
                Outcome::Stay
            }
            ListKey::Confirm => self.confirm(),
            ListKey::Cancel => self.cancel(),
        }
    }

    /// One wheel step, which moves the highlight without wrapping.
    pub(super) fn wheel(&mut self, down: bool) {
        match &mut self.screen {
            Screen::Single(list) | Screen::Side(_, list) => {
                if list.wheel(down) {
                    self.highlighted();
                }
            }
            Screen::Automatic(selected) => {
                *selected = if down {
                    (*selected + 1).min(AUTOMATIC_ROWS.len() - 1)
                } else {
                    selected.saturating_sub(1)
                };
            }
        }
    }

    /// A click on row `index` of the current list selects it and acts on it, as an upstream click
    /// does.
    pub(super) fn click(&mut self, index: usize) -> Outcome {
        match &mut self.screen {
            Screen::Single(list) | Screen::Side(_, list) => {
                if list.selected_index() != index {
                    list.set_selected_index(index);
                    self.highlighted();
                }
                self.confirm()
            }
            Screen::Automatic(selected) => {
                *selected = index;
                self.activate(index)
            }
        }
    }

    /// The upstream `onSelectionChange`: preview the highlighted theme. In single mode, the
    /// `automatic` row previews the pair; in the light and dark lists, each name is previewed
    /// alone.
    fn highlighted(&mut self) {
        let preview = match &self.screen {
            Screen::Single(list) => list.selected_item().map(|item| {
                if item.value == AUTOMATIC {
                    self.pair()
                } else {
                    item.value.clone()
                }
            }),
            Screen::Side(_, list) => list.selected_item().map(|item| item.value.clone()),
            Screen::Automatic(_) => None,
        };
        if preview.is_some() {
            self.preview = preview;
        }
    }

    fn confirm(&mut self) -> Outcome {
        match &self.screen {
            Screen::Single(list) => {
                let Some(value) = list.selected_item().map(|item| item.value.clone()) else {
                    return Outcome::Stay;
                };
                if value == AUTOMATIC {
                    self.preview = Some(self.pair());
                    self.screen = Screen::Automatic(0);
                    return Outcome::Stay;
                }
                self.single.clone_from(&value);
                Outcome::Choose(value)
            }
            Screen::Side(side, list) => {
                let side = *side;
                if let Some(value) = list.selected_item().map(|item| item.value.clone()) {
                    match side {
                        Side::Light => self.light = value,
                        Side::Dark => self.dark = value,
                    }
                }
                self.preview = Some(self.pair());
                self.screen = Screen::Automatic(side.row());
                Outcome::Stay
            }
            Screen::Automatic(row) => {
                let row = *row;
                self.activate(row)
            }
        }
    }

    /// The light and dark lists return to the automatic menu, previewing the pair as it is;
    /// elsewhere the submenu closes.
    fn cancel(&mut self) -> Outcome {
        match &self.screen {
            Screen::Side(side, _) => {
                let row = side.row();
                self.preview = Some(self.pair());
                self.screen = Screen::Automatic(row);
                Outcome::Stay
            }
            _ => Outcome::Cancel,
        }
    }

    /// `SettingsList.activateItem` on the automatic menu's row.
    fn activate(&mut self, row: usize) -> Outcome {
        match row {
            0 | 1 => {
                let side = if row == 0 { Side::Light } else { Side::Dark };
                let current = match side {
                    Side::Light => &self.light,
                    Side::Dark => &self.dark,
                };
                let list = submenu(theme_items(&self.names, current), current);
                self.screen = Screen::Side(side, list);
                Outcome::Stay
            }
            APPLY => Outcome::Choose(self.pair()),
            _ => {
                self.single = self.active_automatic().to_owned();
                self.preview = Some(self.single.clone());
                self.screen = self.single_screen();
                Outcome::Stay
            }
        }
    }

    fn pair(&self) -> String {
        format!("{}/{}", self.light, self.dark)
    }

    /// The upstream `getActiveAutomaticTheme`.
    fn active_automatic(&self) -> &str {
        match self.terminal {
            Appearance::Light => &self.light,
            Appearance::Dark => &self.dark,
        }
    }

    /// The upstream `singleModeThemeItems`: `system`, then `automatic`, then the other themes, with
    /// the single theme highlighted and checked.
    fn single_screen(&self) -> Screen {
        let mut items = theme_items(&self.names, &self.single);
        let system = items
            .iter()
            .position(|item| item.value == SYSTEM)
            .map(|index| items.remove(index));
        let automatic = SelectItem::new(
            AUTOMATIC,
            "  automatic",
            "Use separate themes for light and dark terminal appearance",
        );
        let items = system.into_iter().chain([automatic]).chain(items).collect();
        Screen::Single(submenu(items, &self.single))
    }

    /// The submenu's rows in at most `height` lines, each indented one column as the rest of
    /// the settings panel, and the line of each list item that a click can choose.
    #[cfg(test)]
    pub(super) fn rows(
        &self,
        width: u16,
        height: usize,
    ) -> (Vec<Line<'static>>, Vec<(usize, usize)>) {
        self.rows_with(width, height, &Keymap::defaults(Default::default()))
    }

    pub(super) fn rows_with(
        &self,
        width: u16,
        height: usize,
        keys: &Keymap,
    ) -> (Vec<Line<'static>>, Vec<(usize, usize)>) {
        let inner = width.saturating_sub(1).max(1);
        let mut lines = Vec::new();
        let mut hits = Vec::new();
        match &self.screen {
            Screen::Single(list) => submenu_rows(
                &mut lines,
                &mut hits,
                (
                    "Theme",
                    "Select a theme, or choose automatic to follow terminal appearance.",
                ),
                list,
                inner,
                height,
                keys,
            ),
            Screen::Automatic(_) | Screen::Side(..) => {
                text(&mut lines, "Automatic Theme", heading(), inner);
                lines.push(Line::raw(""));
                let muted = role("muted");
                text(
                    &mut lines,
                    "Choose themes for terminal light and dark appearance.",
                    muted,
                    inner,
                );
                text(
                    &mut lines,
                    "Light/dark detection requires terminal support.",
                    muted,
                    inner,
                );
                lines.push(Line::raw(""));
                match &self.screen {
                    Screen::Side(Side::Light, list) => submenu_rows(
                        &mut lines,
                        &mut hits,
                        (
                            "Light Theme",
                            "Select the theme to use for light terminal appearance",
                        ),
                        list,
                        inner,
                        height,
                        keys,
                    ),
                    Screen::Side(Side::Dark, list) => submenu_rows(
                        &mut lines,
                        &mut hits,
                        (
                            "Dark Theme",
                            "Select the theme to use for dark terminal appearance",
                        ),
                        list,
                        inner,
                        height,
                        keys,
                    ),
                    Screen::Automatic(selected) => {
                        self.settings_rows(&mut lines, &mut hits, *selected, inner, keys);
                    }
                    Screen::Single(_) => unreachable!(),
                }
            }
        }
        let lines = lines
            .into_iter()
            .map(|line| {
                if line.width() == 0 {
                    return line;
                }
                let base = line.style;
                let spans = line
                    .spans
                    .into_iter()
                    .map(|span| Span::styled(span.content, base.patch(span.style)));
                Line::from(
                    [Span::raw(" ")]
                        .into_iter()
                        .chain(spans)
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        (lines, hits)
    }

    /// the upstream TUI's `SettingsList.renderMainList` for the automatic menu.
    fn settings_rows(
        &self,
        lines: &mut Vec<Line<'static>>,
        hits: &mut Vec<(usize, usize)>,
        selected: usize,
        width: u16,
        keys: &Keymap,
    ) {
        let width = usize::from(width);
        let (accent, muted, dim) = (role("accent"), role("muted"), role("dim"));
        let label_width = AUTOMATIC_ROWS
            .iter()
            .map(|(label, ..)| label.width())
            .max()
            .unwrap_or_default()
            .min(LABEL_LIMIT);
        let value_width = width.saturating_sub(2 + label_width + 2 + 2);
        for (row, (label, _, value)) in AUTOMATIC_ROWS.iter().enumerate() {
            let value = match row {
                0 => joined_lines(&self.light),
                1 => joined_lines(&self.dark),
                _ => (*value).to_owned(),
            };
            let is_selected = row == selected;
            let padded = format!(
                "{label}{}",
                " ".repeat(label_width.saturating_sub(label.width()))
            );
            hits.push((lines.len(), row));
            lines.push(Line::from(if is_selected {
                vec![
                    Span::styled("→ ", accent),
                    Span::styled(padded, accent),
                    Span::raw("  "),
                    Span::styled(truncate(&value, value_width), accent),
                ]
            } else {
                vec![
                    Span::raw("  "),
                    Span::raw(padded),
                    Span::raw("  "),
                    Span::styled(truncate(&value, value_width), muted),
                ]
            }));
        }
        let (_, description, _) = AUTOMATIC_ROWS[selected];
        lines.push(Line::raw(""));
        for line in text_lines(
            &[Span::raw(description)],
            width.saturating_sub(4).max(1) as u16,
        ) {
            lines.push(Line::styled(format!("  {line}"), dim));
        }
        lines.push(Line::raw(""));
        let hint = format!(
            "  {}/space to change · {} to cancel",
            keys.text(TuiSelectConfirm),
            keys.text(TuiSelectCancel)
        );
        lines.push(Line::styled(ellipsis(&hint, width), dim));
    }
}

/// `SelectSubmenu`: the title in bold accent, its description, the list and the key hint.
fn submenu_rows(
    lines: &mut Vec<Line<'static>>,
    hits: &mut Vec<(usize, usize)>,
    (title, description): (&str, &str),
    list: &SelectList,
    width: u16,
    height: usize,
    keys: &Keymap,
) {
    text(lines, title, heading(), width);
    lines.push(Line::raw(""));
    text(lines, description, role("muted"), width);
    lines.push(Line::raw(""));
    let hint = format!(
        "  {} to select · {} to go back",
        keys.text(TuiSelectConfirm),
        keys.text(TuiSelectCancel)
    );
    let mut footer = vec![Line::raw("")];
    text(&mut footer, &hint, role("dim"), width);
    let room = height.saturating_sub(lines.len() + footer.len());
    let (rows, shown) = list.render_within(width, room);
    for (offset, index) in shown.enumerate() {
        hits.push((lines.len() + offset, index));
    }
    lines.extend(rows);
    lines.extend(footer);
}

/// The upstream `Text` with no padding: wrapped at word boundaries, made terminal-safe.
fn text(lines: &mut Vec<Line<'static>>, text: &str, style: Style, width: u16) {
    lines.extend(text_lines(&[Span::styled(text.to_owned(), style)], width));
}

fn heading() -> Style {
    role("accent").add_modifier(Modifier::BOLD)
}

/// the upstream TUI's `truncateToWidth` with its default `...`.
fn ellipsis(text: &str, width: usize) -> String {
    if text.width() <= width {
        text.to_owned()
    } else if width <= 3 {
        ".".repeat(width)
    } else {
        format!("{}...", truncate(text, width - 3))
    }
}

/// A `SelectSubmenu` list over `items`, preselecting `current` when it is one of them.
fn submenu(items: Vec<SelectItem>, current: &str) -> SelectList {
    let visible = items.len().min(VISIBLE_ITEMS);
    let mut list = SelectList::new(items, visible).with_columns(Columns::SLASH);
    list.select_value(current);
    list
}

/// The upstream `themeItems`: every theme, the current one checked, `system` with its description.
fn theme_items(names: &[String], current: &str) -> Vec<SelectItem> {
    names
        .iter()
        .map(|name| {
            let mark = if name == current { "✓ " } else { "  " };
            let description = if name == SYSTEM {
                SYSTEM_DESCRIPTION
            } else {
                ""
            };
            SelectItem::new(name.clone(), format!("{mark}{name}"), description)
        })
        .collect()
}

/// The upstream `preferredTheme`: `preferred` when it is offered, else `fallback` when it is, else the
/// first theme.
fn preferred(names: &[String], preferred: Option<&str>, fallback: &str) -> String {
    let offered = |name: &str| names.iter().any(|candidate| candidate == name);
    match preferred {
        Some(name) if offered(name) => name.to_owned(),
        _ if offered(fallback) => fallback.to_owned(),
        _ => names.first().map_or(fallback, String::as_str).to_owned(),
    }
}
