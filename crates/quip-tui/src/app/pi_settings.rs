//! `/pi-settings`: Pi 1.8.0's settings list, `SettingsSelectorComponent`
//! drawn by pi-tui's `SettingsList`, limited to the settings Quip
//! implements. Each change is saved at once and applies in this terminal at
//! once, as Pi saves and applies it. See ../PI-LICENSE for the upstream MIT
//! notice.

use super::{Action, App, keys};
use crate::{
    TerminalMode, TuiError,
    editor::Editor,
    settings::{PreferenceRefusal, Snapshot},
    terminal::TerminalGuard,
    transcript::safe_text,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use quip_types::{
    DoubleEscapeAction, PiThinkingLevel, QuietStartup, ReasoningLevel, SessionId, TreeFilterMode,
    TuiMode,
};
use ratatui::text::{Line, Span};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

// As in the model controls, unit tests resolve each role to a color of its
// own to tell which role a line uses.
#[cfg(not(test))]
use crate::palette::role;
#[cfg(test)]
use tests::role;

/// Pi's `SettingsList` shows at most this many rows, and page keys move
/// by it.
const MAX_VISIBLE: usize = 10;
/// Pi pads labels to the widest one, up to this many columns.
const MAX_LABEL_WIDTH: usize = 36;
const CHANGED_ELSEWHERE: &str = "Settings changed elsewhere. Reopen /pi-settings.";
/// How long quitting waits for the saves not finished yet.
const EXIT_WAIT: Duration = Duration::from_secs(5);
const OVERLAYS_OPEN: &str = "Close active overlays before changing TUI mode";

/// One row of the list, in Pi's order. Pi's other rows join at their
/// positions when Quip has what they change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Setting {
    AutoCompact,
    BlockImages,
    EditorPadding,
    AutocompleteMaxVisible,
    HideThinking,
    QuietStartup,
    DoubleEscapeAction,
    TreeFilterMode,
    ModelThinking,
    TuiMode,
}

impl Setting {
    const ALL: [Self; 10] = [
        Self::AutoCompact,
        Self::BlockImages,
        Self::EditorPadding,
        Self::AutocompleteMaxVisible,
        Self::HideThinking,
        Self::QuietStartup,
        Self::DoubleEscapeAction,
        Self::TreeFilterMode,
        Self::ModelThinking,
        Self::TuiMode,
    ];

    fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|setting| *setting == self)
            .unwrap_or_default()
    }

    fn label(self) -> &'static str {
        match self {
            Self::AutoCompact => "Auto-compact",
            Self::BlockImages => "Block images",
            Self::EditorPadding => "Editor padding",
            Self::AutocompleteMaxVisible => "Autocomplete max items",
            Self::HideThinking => "Hide thinking",
            Self::QuietStartup => "Quiet startup",
            Self::DoubleEscapeAction => "Double-escape action",
            Self::TreeFilterMode => "Tree filter mode",
            Self::ModelThinking => "Default thinking level per model",
            Self::TuiMode => "TUI mode",
        }
    }

    fn description(self) -> String {
        match self {
            Self::AutoCompact => "Automatically compact context when it gets too large".into(),
            Self::BlockImages => "Prevent images from being sent to LLM providers".into(),
            Self::EditorPadding => "Horizontal padding for input editor (0-3)".into(),
            Self::AutocompleteMaxVisible => {
                "Max visible items in autocomplete dropdown (3-20)".into()
            }
            Self::HideThinking => "Hide thinking blocks in assistant responses".into(),
            Self::QuietStartup => {
                "Disable verbose printing at startup (header: keep only the startup header)".into()
            }
            Self::DoubleEscapeAction => {
                "Action when pressing Escape twice with empty editor".into()
            }
            Self::TreeFilterMode => "Default filter when opening /tree".into(),
            Self::ModelThinking => format!(
                "Override the default thinking level for specific models. {} cycles in-session.",
                keys::display(keys::THINKING_CYCLE)
            ),
            Self::TuiMode => {
                "Interface layout; regular mode uses the terminal's normal scrollback".into()
            }
        }
    }

    /// The values Enter or Space cycles through. The per-model row opens a
    /// submenu instead.
    fn values(self) -> &'static [&'static str] {
        match self {
            Self::AutoCompact | Self::BlockImages | Self::HideThinking => &["true", "false"],
            Self::EditorPadding => &["0", "1", "2", "3"],
            Self::AutocompleteMaxVisible => &["3", "5", "7", "10", "15", "20"],
            Self::QuietStartup => &["true", "header", "false"],
            Self::DoubleEscapeAction => &["tree", "fork", "none"],
            Self::TreeFilterMode => &["default", "no-tools", "user-only", "labeled-only", "all"],
            Self::ModelThinking => &[],
            Self::TuiMode => &["regular", "fullscreen"],
        }
    }

    /// The settings key a change saves.
    fn path(self) -> &'static str {
        match self {
            Self::AutoCompact => "context.auto_compaction",
            Self::BlockImages => "images.block_images",
            Self::EditorPadding => "ui.editor_padding_x",
            Self::AutocompleteMaxVisible => "ui.autocomplete_max_visible",
            Self::HideThinking => "appearance.hide_thinking",
            Self::QuietStartup => "ui.quiet_startup",
            Self::DoubleEscapeAction => "ui.double_escape_action",
            Self::TreeFilterMode => "ui.tree_filter_mode",
            Self::ModelThinking => "thinking.models",
            Self::TuiMode => "ui.tui_mode",
        }
    }
}

/// What one saved change writes: a row's key, or one model's level in
/// `[thinking.models]`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Target {
    Setting(Setting),
    Level(String),
}

impl Target {
    fn path(&self) -> String {
        match self {
            Self::Setting(setting) => setting.path().into(),
            Self::Level(model) => format!("{}.{}", Setting::ModelThinking.path(), quoted(model)),
        }
    }
}

/// A TOML basic string, so a model ID with dots or quotes names one key.
fn quoted(key: &str) -> String {
    let mut quoted = String::from('"');
    for character in key.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            character if character.is_control() => {
                quoted.push_str(&format!("\\u{:04X}", u32::from(character)));
            }
            character => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

fn flag(value: bool) -> String {
    value.to_string()
}

fn quiet_value(quiet: QuietStartup) -> &'static str {
    match quiet {
        QuietStartup::Off => "false",
        QuietStartup::Header => "header",
        QuietStartup::On => "true",
    }
}

fn escape_value(action: DoubleEscapeAction) -> &'static str {
    match action {
        DoubleEscapeAction::Tree => "tree",
        DoubleEscapeAction::Fork => "fork",
        DoubleEscapeAction::None => "none",
    }
}

fn filter_value(filter: TreeFilterMode) -> &'static str {
    match filter {
        TreeFilterMode::Default => "default",
        TreeFilterMode::NoTools => "no-tools",
        TreeFilterMode::UserOnly => "user-only",
        TreeFilterMode::LabeledOnly => "labeled-only",
        TreeFilterMode::All => "all",
    }
}

fn mode_value(mode: TuiMode) -> &'static str {
    match mode {
        TuiMode::Fullscreen => "fullscreen",
        TuiMode::Regular => "regular",
    }
}

fn parse_mode(value: &str) -> TuiMode {
    if value == "regular" {
        TuiMode::Regular
    } else {
        TuiMode::Fullscreen
    }
}

/// Pi's `modelThinkingOverridesSummary`.
fn summary(levels: &BTreeMap<String, String>) -> String {
    match levels.len() {
        0 => "none".into(),
        count => format!("{count} configured"),
    }
}

/// What each key held when this terminal read the settings, which the
/// first save over it expects.
fn saved_values(snapshot: &Snapshot) -> HashMap<Target, Option<String>> {
    let preferences = &snapshot.preferences;
    let ui = preferences.ui;
    let mut saved: HashMap<Target, Option<String>> = [
        (
            Setting::AutoCompact,
            flag(preferences.context.auto_compaction),
        ),
        (Setting::BlockImages, flag(preferences.images.block_images)),
        (Setting::EditorPadding, ui.editor_padding_x.to_string()),
        (
            Setting::AutocompleteMaxVisible,
            ui.autocomplete_max_visible.to_string(),
        ),
        (
            Setting::HideThinking,
            flag(snapshot.draft.appearance.hide_thinking),
        ),
        (Setting::QuietStartup, quiet_value(ui.quiet_startup).into()),
        (
            Setting::DoubleEscapeAction,
            escape_value(ui.double_escape_action).into(),
        ),
        (
            Setting::TreeFilterMode,
            filter_value(ui.tree_filter_mode).into(),
        ),
        (Setting::TuiMode, mode_value(ui.tui_mode).into()),
    ]
    .into_iter()
    .map(|(setting, value)| (Target::Setting(setting), Some(value)))
    .collect();
    saved.extend(
        preferences
            .thinking
            .models
            .iter()
            .map(|(model, level)| (Target::Level(model.clone()), Some(level.clone()))),
    );
    saved
}

/// The panel's lines between its borders, and the search cursor when a
/// search shows.
pub(super) type Rows = (Vec<Line<'static>>, Option<(u16, u16)>);

/// What a key or click in the panel asks of the app.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Effect {
    Stay,
    Close,
    /// A row took its next value; `previous` is the value it showed before.
    Change {
        setting: Setting,
        previous: String,
    },
    /// The per-model row opens its submenu, which needs the chat's models.
    OpenLevels,
    /// The submenu saved a level for `model`, or cleared it with `None`;
    /// `previous` is the level it replaced.
    Level {
        model: String,
        level: Option<String>,
        previous: Option<String>,
    },
}

/// The open `/pi-settings` list.
pub(super) struct Panel {
    /// Each row's value, in [`Setting::ALL`] order. The per-model row shows
    /// Pi's summary.
    values: [String; 10],
    /// `[thinking.models]`, as saved and as this panel changed it.
    levels: BTreeMap<String, String>,
    /// The rows, [`Setting::ALL`] outside tests.
    items: Vec<Setting>,
    search: Editor,
    /// The rows the search keeps, best match first.
    shown: Vec<Setting>,
    selected: usize,
    /// The row a left button press selected, which its release activates.
    pressed: Option<usize>,
    /// The screen row of the panel's first line in fullscreen.
    pub(super) origin: i64,
    /// How many lines the panel drew last.
    height: usize,
    /// The per-model submenu, which replaces the list while open.
    submenu: Option<levels::Levels>,
    /// The saved `[thinking].default`, which `(clear override)` names.
    global_default: Option<String>,
}

impl Panel {
    /// The panel over `snapshot`. Hide thinking and TUI mode show what this
    /// terminal shows, as Pi's list shows its live `hideThinkingBlock` and
    /// layout.
    fn new(snapshot: &Snapshot, hide_thinking: bool, layout: TerminalMode) -> Self {
        let preferences = &snapshot.preferences;
        let ui = preferences.ui;
        let levels = preferences.thinking.models.clone();
        let values = Setting::ALL.map(|setting| match setting {
            Setting::AutoCompact => flag(preferences.context.auto_compaction),
            Setting::BlockImages => flag(preferences.images.block_images),
            Setting::EditorPadding => ui.editor_padding_x.to_string(),
            Setting::AutocompleteMaxVisible => ui.autocomplete_max_visible.to_string(),
            Setting::HideThinking => flag(hide_thinking),
            Setting::QuietStartup => quiet_value(ui.quiet_startup).into(),
            Setting::DoubleEscapeAction => escape_value(ui.double_escape_action).into(),
            Setting::TreeFilterMode => filter_value(ui.tree_filter_mode).into(),
            Setting::ModelThinking => summary(&levels),
            Setting::TuiMode => match layout {
                TerminalMode::Fullscreen => "fullscreen".into(),
                TerminalMode::Regular => "regular".into(),
            },
        });
        Self {
            values,
            levels,
            items: Setting::ALL.to_vec(),
            search: Editor::new(),
            shown: Setting::ALL.to_vec(),
            selected: 0,
            pressed: None,
            origin: 0,
            height: 0,
            submenu: None,
            global_default: preferences
                .thinking
                .default
                .map(|level| level.as_str().to_owned()),
        }
    }

    pub(super) fn value(&self, setting: Setting) -> &str {
        &self.values[setting.index()]
    }

    /// Shows `value` for `target`, as a save or a failed save leaves it.
    fn show(&mut self, target: &Target, value: Option<&str>) {
        match target {
            Target::Setting(setting) => {
                self.values[setting.index()] = value.unwrap_or_default().to_owned();
            }
            Target::Level(model) => {
                match value {
                    Some(level) => self.levels.insert(model.clone(), level.to_owned()),
                    None => self.levels.remove(model),
                };
                self.values[Setting::ModelThinking.index()] = summary(&self.levels);
            }
        }
    }

    /// Pi's `getVisibleRange`: the selection is centred where it can be.
    fn visible(&self) -> (usize, usize) {
        let total = self.shown.len();
        let start = self
            .selected
            .saturating_sub(MAX_VISIBLE / 2)
            .min(total.saturating_sub(MAX_VISIBLE));
        (start, (start + MAX_VISIBLE).min(total))
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Effect {
        if let Some(submenu) = &mut self.submenu {
            return match submenu.key(key, &self.levels) {
                levels::Outcome::Stay => Effect::Stay,
                // Pi's `closeSubmenu`: the row shows the new summary and
                // the selection returns to it.
                levels::Outcome::Close => {
                    self.submenu = None;
                    self.values[Setting::ModelThinking.index()] = summary(&self.levels);
                    Effect::Stay
                }
                levels::Outcome::Chosen { model, level } => {
                    let previous = match &level {
                        Some(level) => self.levels.insert(model.clone(), level.clone()),
                        None => self.levels.remove(&model),
                    };
                    Effect::Level {
                        model,
                        level,
                        previous,
                    }
                }
            };
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let total = self.shown.len();
        match key.code {
            KeyCode::Up if key.modifiers.is_empty() => {
                if total > 0 {
                    self.selected = self.selected.checked_sub(1).unwrap_or(total - 1);
                }
            }
            KeyCode::Down if key.modifiers.is_empty() => {
                if total > 0 {
                    self.selected = (self.selected + 1) % total;
                }
            }
            // Pi's `getSelectPageIndex`: a page, clamped to the list.
            KeyCode::PageUp if key.modifiers.is_empty() => {
                self.selected = self.selected.saturating_sub(MAX_VISIBLE);
            }
            KeyCode::PageDown if key.modifiers.is_empty() => {
                if total > 0 {
                    self.selected = (self.selected + MAX_VISIBLE).min(total - 1);
                }
            }
            KeyCode::Enter if key.modifiers.is_empty() => return self.activate(),
            KeyCode::Char(' ') if key.modifiers.is_empty() && self.search.is_empty() => {
                return self.activate();
            }
            KeyCode::Esc => return Effect::Close,
            KeyCode::Char('c') if control => return Effect::Close,
            _ => {
                let before = self.search.text().to_owned();
                super::input::dialog_key(&mut self.search, key, true);
                if self.search.text() != before {
                    self.filter();
                }
            }
        }
        Effect::Stay
    }

    /// Pasted text goes to the search on one line.
    pub(super) fn paste(&mut self, text: &str) {
        if let Some(submenu) = &mut self.submenu {
            submenu.paste(text);
            return;
        }
        let text: String = text.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
        if !text.is_empty() && self.search.insert(&text).is_ok() {
            self.filter();
        }
    }

    /// Pi's `applyFilter`: `fuzzyFilter` on the labels, and the selection
    /// back at the top.
    fn filter(&mut self) {
        self.shown =
            quip_types::fuzzy::fuzzy_filter(self.items.clone(), self.search.text(), |setting| {
                setting.label()
            });
        self.selected = 0;
    }

    /// Pi's `activateItem`: the next value, or the first when the current
    /// one is not in the list.
    fn activate(&mut self) -> Effect {
        let Some(&setting) = self.shown.get(self.selected) else {
            return Effect::Stay;
        };
        if setting == Setting::ModelThinking {
            return Effect::OpenLevels;
        }
        let values = setting.values();
        if values.is_empty() {
            return Effect::Stay;
        }
        let current = self.value(setting);
        let next = values
            .iter()
            .position(|value| *value == current)
            .map_or(0, |index| (index + 1) % values.len());
        let previous =
            std::mem::replace(&mut self.values[setting.index()], values[next].to_owned());
        Effect::Change { setting, previous }
    }

    /// Pi's `handleMouse` in fullscreen: the wheel moves the selection, a
    /// press selects a row and its release activates it. `None` leaves the
    /// event to the transcript.
    pub(super) fn mouse(&mut self, mouse: MouseEvent) -> Option<Effect> {
        // Pi's submenus take no mouse events.
        if self.submenu.is_some() {
            return None;
        }
        let row = usize::try_from(i64::from(mouse.row) - self.origin).ok()?;
        if row >= self.height {
            return None;
        }
        // The search row takes the event, the blank line under it does not.
        if row == 0 {
            return Some(Effect::Stay);
        }
        if row == 1 || self.shown.is_empty() {
            return None;
        }
        let (start, end) = self.visible();
        let item = start + row - 2;
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.selected = self.selected.saturating_sub(1);
                Some(Effect::Stay)
            }
            MouseEventKind::ScrollDown => {
                self.selected = (self.selected + 1).min(self.shown.len() - 1);
                Some(Effect::Stay)
            }
            MouseEventKind::Down(MouseButton::Left) if item < end => {
                self.pressed = Some(item);
                self.selected = item;
                Some(Effect::Stay)
            }
            MouseEventKind::Up(MouseButton::Left) if item < end => {
                self.selected = self.pressed.take().unwrap_or(item);
                Some(self.activate())
            }
            _ => None,
        }
    }

    /// The panel's lines between the borders, and the search cursor.
    pub(super) fn rows(&mut self, width: u16) -> Rows {
        if let Some(submenu) = &self.submenu {
            let (lines, cursor) = submenu.rows(width, &self.levels);
            self.height = lines.len();
            return (lines, cursor);
        }
        let columns = usize::from(width);
        let accent = role("accent");
        let dim = role("dim");
        let view = self.search.display(width.saturating_sub(3).max(1), 1);
        let mut lines = vec![
            Line::raw(format!(
                "> {}",
                view.lines.first().map(String::as_str).unwrap_or_default()
            )),
            Line::raw(""),
        ];
        let cursor = (view.cursor.0.saturating_add(2), 0);
        if self.shown.is_empty() {
            lines.push(fit(Line::styled("  No matching settings", dim), columns));
        } else {
            let label_width = self
                .items
                .iter()
                .map(|setting| setting.label().width())
                .max()
                .unwrap_or_default()
                .min(MAX_LABEL_WIDTH);
            let (start, end) = self.visible();
            for index in start..end {
                let setting = self.shown[index];
                let selected = index == self.selected;
                let label = setting.label();
                let padded = format!(
                    "{label}{}",
                    " ".repeat(label_width.saturating_sub(label.width()))
                );
                let room = columns
                    .saturating_sub(2 + label_width + 2)
                    .saturating_sub(2);
                let value = super::render::truncate(&safe_text(self.value(setting)), room, "");
                let line = if selected {
                    Line::from(vec![
                        Span::styled("→ ", accent),
                        Span::styled(padded, accent),
                        Span::raw("  "),
                        Span::styled(value, accent),
                    ])
                } else {
                    Line::from(vec![
                        Span::raw("  "),
                        Span::raw(padded),
                        Span::raw("  "),
                        Span::styled(value, role("muted")),
                    ])
                };
                lines.push(fit(line, columns));
            }
            if start > 0 || end < self.shown.len() {
                let position = format!("  ({}/{})", self.selected + 1, self.shown.len());
                lines.push(Line::styled(
                    super::render::truncate(&position, columns.saturating_sub(2), ""),
                    dim,
                ));
            }
            if let Some(setting) = self.shown.get(self.selected) {
                lines.push(Line::raw(""));
                for row in wrap(&setting.description(), columns.saturating_sub(4)) {
                    lines.push(Line::styled(format!("  {row}"), dim));
                }
            }
        }
        lines.push(Line::raw(""));
        lines.push(fit(Line::styled(hint(), dim), columns));
        self.height = lines.len();
        (lines, Some(cursor))
    }
}

/// Pi's `SettingsList` hint, built from the select keys as Pi builds it.
fn hint() -> String {
    let mut confirm = keys::SELECT_CONFIRM.to_vec();
    confirm.push("space");
    format!(
        "  Type to search · {} to change · {} to cancel",
        confirm.join("/"),
        keys::SELECT_CANCEL.join("/")
    )
}

/// Pi's `truncateToWidth(line, width)`: a wider line keeps what fits before
/// an unstyled `...`, which a very narrow width clips.
fn fit(line: Line<'static>, width: usize) -> Line<'static> {
    if line.width() <= width {
        return line;
    }
    let ellipsis = width.min(3);
    let mut remaining = width - ellipsis;
    let mut spans = Vec::new();
    for span in line.spans {
        if remaining == 0 {
            break;
        }
        let text = super::render::truncate(&span.content, remaining, "");
        remaining -= text.width();
        spans.push(Span::styled(text, line.style.patch(span.style)));
    }
    spans.push(Span::raw(".".repeat(ellipsis)));
    Line::from(spans)
}

/// Pi's `wrapTextWithAnsi` for plain text: words fill each row, a word
/// wider than a row is broken, and the text's indent stays on its first
/// row.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let body = text.trim_start_matches(' ');
    let blank = |row: &str| row.trim_start_matches(' ').is_empty();
    let mut rows = Vec::new();
    let mut row = " ".repeat((text.len() - body.len()).min(width - 1));
    for word in body.split(' ') {
        let gap = usize::from(!blank(&row));
        if row.width() + gap + word.width() <= width {
            if gap == 1 {
                row.push(' ');
            }
            row.push_str(word);
            continue;
        }
        if !blank(&row) {
            rows.push(std::mem::take(&mut row));
        }
        for grapheme in word.graphemes(true) {
            if row.width() + grapheme.width() > width && !blank(&row) {
                rows.push(std::mem::take(&mut row));
            }
            row.push_str(grapheme);
        }
    }
    rows.push(row);
    rows
}

/// One saved change.
struct Write {
    target: Target,
    value: Option<String>,
    /// Ctrl+T's save of whether thinking is hidden. As Pi's Ctrl+T does, it
    /// writes over whatever is saved, and a failure is silent: the choice
    /// still holds in this terminal.
    quiet: bool,
}

struct Running {
    write: Write,
    result: oneshot::Receiver<Result<(), PreferenceRefusal>>,
}

/// The panel's saves, which outlive it: a change saves after the panel
/// closes, and a failed save still restores the value it replaced. Ctrl+T
/// saves on the same queue, so its writes and the panel's land in the order
/// they were made, as Pi's settings writes share one queue.
#[derive(Default)]
struct Writes {
    /// One save at a time, so saves of one key land in order.
    running: Option<Running>,
    /// Saves waiting their turn, at most one per key: a newer change to a
    /// key replaces its queued save.
    queued: VecDeque<Write>,
    /// What each key held when this terminal last read or saved it, which
    /// the next save over it expects.
    saved: HashMap<Target, Option<String>>,
    /// What each key showed before its first change not yet saved, which a
    /// failed save restores.
    restore: HashMap<Target, Option<String>>,
    /// Per model, the chat's level around the levels not yet saved for
    /// its model, which a failed save restores.
    chat: HashMap<String, ChatLevel>,
}

/// The chat's level around the levels `/pi-settings` saves for its model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChatLevel {
    session: SessionId,
    /// The chat's level before the first change not yet saved.
    before: ReasoningLevel,
    /// The level the latest change gave the chat.
    set: ReasoningLevel,
}

impl Writes {
    fn change(&mut self, target: Target, previous: Option<String>, value: Option<String>) {
        self.restore.entry(target.clone()).or_insert(previous);
        self.queue(Write {
            target,
            value,
            quiet: false,
        });
    }

    /// Ctrl+T's change, which holds whether or not it saves, so a later
    /// change that is refused restores it.
    fn change_quietly(&mut self, target: Target, value: Option<String>) {
        self.restore.insert(target.clone(), value.clone());
        self.queue(Write {
            target,
            value,
            quiet: true,
        });
    }

    /// Queues `write`, replacing a queued write of the same key.
    fn queue(&mut self, write: Write) {
        match self
            .queued
            .iter_mut()
            .find(|queued| queued.target == write.target)
        {
            Some(queued) => *queued = write,
            None => self.queued.push_back(write),
        }
    }

    /// The saves not finished, oldest first.
    fn outstanding(&self) -> impl Iterator<Item = &Write> {
        self.running
            .as_ref()
            .map(|running| &running.write)
            .into_iter()
            .chain(&self.queued)
    }
}

/// `/pi-settings`: the open list and its saves.
#[derive(Default)]
pub(super) struct PiSettings {
    pub(super) panel: Option<Panel>,
    writes: Writes,
    /// The layout the TUI mode row switched to, for the event loop.
    layout: Option<TerminalMode>,
    /// The chat's level a refused save restores, with its model, once the
    /// chat change in flight has its answer.
    revert: Option<(String, ChatLevel)>,
}

impl PiSettings {
    /// Whether a save is in flight or waiting, or a refused one waits to
    /// restore the chat's level, which the draw tick polls.
    pub(super) fn saving(&self) -> bool {
        self.writes.outstanding().next().is_some() || self.revert.is_some()
    }

    /// The layout to switch the terminal to, once.
    pub(super) fn take_layout(&mut self) -> Option<TerminalMode> {
        self.layout.take()
    }
}

impl App {
    /// `/pi-settings`, which `/settings` also hands over to. It reads the
    /// saved settings each time it opens.
    pub(super) fn open_pi_settings(&mut self) {
        let (Some(paths), Some(source)) = (self.paths.as_ref(), self.settings_source.as_deref())
        else {
            self.status = "Global settings are unavailable.".into();
            return;
        };
        let snapshot = match source.open(paths) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.status = safe_text(&error);
                return;
            }
        };
        let layout = if self.fullscreen {
            TerminalMode::Fullscreen
        } else {
            TerminalMode::Regular
        };
        let mut panel = Panel::new(&snapshot, !self.thinking, layout);
        let writes = &mut self.pi_settings.writes;
        let mut saved = saved_values(&snapshot);
        // A save still on its way keeps what it expects, and the panel
        // shows the value it is saving.
        for write in writes.outstanding() {
            if let Some(expected) = writes.saved.get(&write.target) {
                saved.insert(write.target.clone(), expected.clone());
            }
            panel.show(&write.target, write.value.as_deref());
        }
        writes.saved = saved;
        self.input.menu.close();
        self.pi_settings.panel = Some(panel);
    }

    pub(super) fn pi_settings_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        let Some(panel) = &mut self.pi_settings.panel else {
            return;
        };
        match panel.key(key) {
            Effect::Level {
                model,
                level,
                previous,
            } => self.change_pi_level(model, level, previous, actions),
            effect => self.pi_settings_effect(effect),
        }
    }

    /// Pasted text goes to the open list's search.
    pub(super) fn pi_settings_paste(&mut self, text: &str) {
        if let Some(panel) = &mut self.pi_settings.panel {
            panel.paste(text);
        }
    }

    /// The list's share of a mouse event in fullscreen; `false` leaves it
    /// to the transcript.
    pub(super) fn pi_settings_mouse(&mut self, mouse: MouseEvent) -> bool {
        let Some(effect) = self
            .pi_settings
            .panel
            .as_mut()
            .and_then(|panel| panel.mouse(mouse))
        else {
            return false;
        };
        self.pi_settings_effect(effect);
        true
    }

    /// The list's lines between its borders, and the search cursor.
    pub(super) fn pi_settings_rows(&mut self, width: u16) -> Option<Rows> {
        self.pi_settings
            .panel
            .as_mut()
            .map(|panel| panel.rows(width))
    }

    /// The open list in place of the editor, as Pi's settings selector
    /// replaces it: a blank row and the list between two rules, for the
    /// footer to follow, and the search cursor on the screen.
    pub(super) fn pi_settings_dock(&mut self, width: u16, height: u16) -> Option<Rows> {
        let (body, cursor) = self.pi_settings_rows(width)?;
        let rule = Line::styled("─".repeat(usize::from(width)), role("border"));
        let mut dock = vec![Line::raw(""), rule.clone()];
        dock.extend(body);
        dock.push(rule);
        // As for the settings modal: two rows precede the list, and the
        // footer's two rows follow the dock.
        if let Some(panel) = &mut self.pi_settings.panel {
            panel.origin = i64::from(height) - dock.len() as i64;
        }
        Some((
            dock,
            cursor.map(|(column, row)| (column, row.saturating_add(2))),
        ))
    }

    /// Switches the terminal to the layout the TUI mode row chose, as Pi's
    /// `switchTuiMode` does. `layout` is the terminal's layout, and
    /// `chat_layout` the one a chat attached later keeps. Returns whether
    /// the screen needs drawing.
    pub(super) fn switch_pi_layout(
        &mut self,
        terminal: &mut TerminalGuard,
        layout: &mut TerminalMode,
        chat_layout: &mut TerminalMode,
    ) -> Result<bool, TuiError> {
        let Some(mode) = self.pi_settings.take_layout().filter(|mode| mode != layout) else {
            return Ok(false);
        };
        terminal.switch_layout(mode)?;
        *layout = mode;
        *chat_layout = mode;
        self.fullscreen = mode == TerminalMode::Fullscreen;
        Ok(true)
    }

    /// Carries out what a key or click asks, except a level chosen in the
    /// submenu, which only a key chooses.
    fn pi_settings_effect(&mut self, effect: Effect) {
        match effect {
            Effect::Stay | Effect::Level { .. } => {}
            Effect::Close => self.pi_settings.panel = None,
            Effect::Change { setting, previous } => self.change_pi_setting(setting, previous),
            Effect::OpenLevels => self.open_pi_levels(),
        }
    }

    /// Opens the per-model submenu over the chat's models, as the daemon
    /// last reported them. `(clear override)` names the saved default, else
    /// the daemon's, else `high`.
    fn open_pi_levels(&mut self) {
        let state = self.models.state();
        let Some(panel) = &mut self.pi_settings.panel else {
            return;
        };
        let global_default = panel
            .global_default
            .clone()
            .or_else(|| state.and_then(|state| state.thinking_default.clone()))
            .unwrap_or_else(|| ReasoningLevel::High.as_str().to_owned());
        panel.submenu = Some(levels::Levels::new(state, global_default));
    }

    /// Saves a level chosen for a model, or clears it. A level for the
    /// chat's model applies to the chat at once, and clearing it gives the
    /// chat the global default, as Pi's callbacks set the session's level.
    /// The chat's level before the first such change waits beside the save,
    /// for a refusal to restore.
    fn change_pi_level(
        &mut self,
        model: String,
        level: Option<String>,
        previous: Option<String>,
        actions: &mpsc::Sender<Action>,
    ) {
        let chat = self.models.state().and_then(|state| {
            let chat_model = state
                .models
                .iter()
                .find(|candidate| candidate.id == model && candidate.id == state.display.model)?;
            let requested = match &level {
                Some(level) => level.clone(),
                None => self
                    .pi_settings
                    .panel
                    .as_ref()
                    .and_then(|panel| panel.global_default.clone())
                    .or_else(|| state.thinking_default.clone())
                    .unwrap_or_else(|| ReasoningLevel::High.as_str().to_owned()),
            };
            let set = PiThinkingLevel::parse(&requested)?.clamp(&chat_model.thinking_levels)?;
            let before = PiThinkingLevel::parse(&state.display.thinking)
                .and_then(PiThinkingLevel::reasoning);
            Some((state.session_id, set, before))
        });
        self.pi_settings
            .writes
            .change(Target::Level(model.clone()), previous, level);
        self.start_pi_write();
        let Some((session, set, before)) = chat else {
            return;
        };
        if self.set_chat_thinking_quietly(actions, set)
            && let Some(before) = before
        {
            self.pi_settings
                .writes
                .chat
                .entry(model)
                .and_modify(|chat| *chat = ChatLevel { set, ..*chat })
                .or_insert(ChatLevel {
                    session,
                    before,
                    set,
                });
        }
    }

    /// Returns the chat to its level from before a refused level save for
    /// its model, once no chat change waits for its answer, and only while
    /// the chat still shows the level that save gave it: a change made
    /// since stays. Returns whether it settled the return.
    fn revert_chat_level(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        if self.pi_settings.revert.is_none() || self.chat_change_pending() {
            return false;
        }
        let Some((model, chat)) = self.pi_settings.revert.take() else {
            return false;
        };
        let unchanged = self.models.state().is_some_and(|state| {
            state.session_id == chat.session
                && state.display.model == model
                && state.display.thinking == chat.set.as_str()
        });
        if unchanged && chat.before != chat.set {
            self.set_chat_thinking_quietly(actions, chat.before);
        }
        true
    }

    /// Applies a row's new value in this terminal and saves it.
    fn change_pi_setting(&mut self, setting: Setting, previous: String) {
        let overlay = self.overlay_open();
        let Some(panel) = &mut self.pi_settings.panel else {
            return;
        };
        let value = panel.value(setting).to_owned();
        if setting == Setting::TuiMode {
            // Pi's `switchTuiMode` refuses while an overlay is open, and the
            // row keeps the layout.
            if overlay {
                panel.show(&Target::Setting(setting), Some(&previous));
                self.status = OVERLAYS_OPEN.into();
                return;
            }
            self.status = format!("TUI mode: {value}");
        }
        let target = Target::Setting(setting);
        self.apply_pi_setting(&target, Some(&value));
        self.pi_settings
            .writes
            .change(target, Some(previous), Some(value));
        self.start_pi_write();
    }

    /// Saves Ctrl+T's choice as `appearance.hide_thinking`, as Pi's Ctrl+T
    /// saves `hideThinkingBlock`: only that key changes, on the queue the
    /// list's saves use, so a Ctrl+T and a **Hide thinking** change land in
    /// the order they were made, and the newest choice is saved last.
    /// Without a settings file the write is refused and creates none, since
    /// a new file would hold every default; the choice still holds here.
    pub(super) fn save_hide_thinking(&mut self, hide: bool) {
        if self.paths.is_none() || self.settings_source.is_none() {
            return;
        }
        self.pi_settings
            .writes
            .change_quietly(Target::Setting(Setting::HideThinking), Some(flag(hide)));
        self.start_pi_write();
    }

    /// Whether something other than the list is open over the chat, which
    /// a layout switch would lose.
    fn overlay_open(&self) -> bool {
        self.search.is_some()
            || self.models.modal.is_some()
            || self.settings.is_some()
            || self.tree.is_some()
            || self.rename_dialog.is_some()
            || self.delete_dialog.is_some()
            || self.import_prompt.is_some()
    }

    /// What a value does in this terminal at once, as Pi's callbacks apply
    /// it. The rest is read when it is used, such as the double-Escape
    /// action, or by the daemon.
    fn apply_pi_setting(&mut self, target: &Target, value: Option<&str>) {
        let (Target::Setting(setting), Some(value)) = (target, value) else {
            return;
        };
        let mut ui = self.preferences.ui;
        match setting {
            Setting::AutoCompact => {
                let automatic = value == "true";
                self.models.show_automatic_compaction(automatic);
                if let Some(profile) = &mut self.profile {
                    profile.automatic_compaction = automatic;
                    if let Some(policy) = &mut profile.context_policy {
                        policy.automatic = automatic;
                    }
                }
            }
            Setting::HideThinking => {
                self.thinking = value != "true";
                self.transcript.set_visibility(self.thinking, self.tools);
            }
            Setting::EditorPadding => {
                ui.editor_padding_x = value.parse().unwrap_or(ui.editor_padding_x);
            }
            Setting::AutocompleteMaxVisible => {
                ui.autocomplete_max_visible = value.parse().unwrap_or(ui.autocomplete_max_visible);
            }
            Setting::QuietStartup => {
                ui.quiet_startup = match value {
                    "true" => QuietStartup::On,
                    "header" => QuietStartup::Header,
                    _ => QuietStartup::Off,
                };
            }
            Setting::DoubleEscapeAction => {
                ui.double_escape_action = match value {
                    "fork" => DoubleEscapeAction::Fork,
                    "none" => DoubleEscapeAction::None,
                    _ => DoubleEscapeAction::Tree,
                };
            }
            Setting::TreeFilterMode => {
                ui.tree_filter_mode = match value {
                    "no-tools" => TreeFilterMode::NoTools,
                    "user-only" => TreeFilterMode::UserOnly,
                    "labeled-only" => TreeFilterMode::LabeledOnly,
                    "all" => TreeFilterMode::All,
                    _ => TreeFilterMode::Default,
                };
            }
            Setting::TuiMode => {
                ui.tui_mode = parse_mode(value);
                self.pi_settings.layout = Some(ui.tui_mode.into());
            }
            Setting::BlockImages | Setting::ModelThinking => {}
        }
        self.apply_ui(ui);
    }

    /// Starts the next queued save when none is running.
    fn start_pi_write(&mut self) {
        let writes = &mut self.pi_settings.writes;
        if writes.running.is_some() {
            return;
        }
        let Some(write) = writes.queued.pop_front() else {
            return;
        };
        let expected = writes.saved.get(&write.target).cloned().flatten();
        let (sender, result) = oneshot::channel();
        match (self.paths.as_ref(), self.settings_source.as_deref()) {
            (Some(paths), Some(source)) if write.quiet => {
                let save =
                    source.set_preference(paths, &write.target.path(), write.value.as_deref());
                tokio::spawn(async move {
                    let _ = sender.send(save.await.map_err(PreferenceRefusal::Failed));
                });
            }
            (Some(paths), Some(source)) => {
                let save = source.replace_preference(
                    paths,
                    &write.target.path(),
                    expected.as_deref(),
                    write.value.as_deref(),
                );
                tokio::spawn(async move {
                    let _ = sender.send(save.await);
                });
            }
            _ => {
                let _ = sender.send(Err(PreferenceRefusal::Failed(
                    "global settings are unavailable".into(),
                )));
            }
        }
        writes.running = Some(Running { write, result });
    }

    /// Takes a finished save, as [`App::pi_write_finished`] describes, and
    /// restores the chat's level a refused one left waiting.
    pub(super) fn poll_pi_settings(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        let reverted = self.revert_chat_level(actions);
        let Some(running) = &mut self.pi_settings.writes.running else {
            return reverted;
        };
        let outcome = match running.result.try_recv() {
            Ok(outcome) => outcome,
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(oneshot::error::TryRecvError::Closed) => Err(write_stopped()),
        };
        self.pi_write_finished(outcome, actions);
        true
    }

    /// Waits for the saves still running or queued when the terminal
    /// quits, for at most [`EXIT_WAIT`], so a change made just before
    /// quitting is kept, as Pi's synchronous writes keep it.
    pub(super) async fn finish_pi_settings(&mut self, actions: &mpsc::Sender<Action>) {
        self.finish_pi_writes(actions, EXIT_WAIT).await;
    }

    async fn finish_pi_writes(&mut self, actions: &mpsc::Sender<Action>, limit: Duration) {
        let deadline = tokio::time::Instant::now() + limit;
        while let Some(running) = &mut self.pi_settings.writes.running {
            let outcome = match tokio::time::timeout_at(deadline, &mut running.result).await {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(_)) => Err(write_stopped()),
                Err(_) => return,
            };
            self.pi_write_finished(outcome, actions);
        }
    }

    /// Ends the running save with its outcome and starts the next one. A
    /// refused save restores the value the key showed before its first
    /// unsaved change, in the panel and in this terminal, and the status
    /// says why; a saved one says nothing, as Pi says nothing. A refused
    /// save of Ctrl+T's choice says nothing either and restores nothing.
    fn pi_write_finished(
        &mut self,
        outcome: Result<(), PreferenceRefusal>,
        actions: &mpsc::Sender<Action>,
    ) {
        let writes = &mut self.pi_settings.writes;
        let Some(Running { write, .. }) = writes.running.take() else {
            return;
        };
        match outcome {
            Ok(()) => {
                writes
                    .saved
                    .insert(write.target.clone(), write.value.clone());
                if !writes
                    .outstanding()
                    .any(|other| other.target == write.target)
                {
                    writes.restore.remove(&write.target);
                    if let Target::Level(model) = &write.target {
                        writes.chat.remove(model);
                    }
                }
                // The daemon reads these when it answers, so the chat's
                // model state follows the save.
                if matches!(
                    write.target,
                    Target::Setting(Setting::AutoCompact) | Target::Level(_)
                ) && let Some(session) = &self.session
                {
                    let _ = actions.try_send(Action::ReadChatModels(session.id));
                }
            }
            Err(_) if write.quiet => {
                if !writes
                    .outstanding()
                    .any(|other| other.target == write.target)
                {
                    writes.restore.remove(&write.target);
                }
            }
            Err(refusal) => {
                // Ctrl+T's choice, made after this change, still saves.
                writes
                    .queued
                    .retain(|queued| queued.quiet || queued.target != write.target);
                let restore = writes
                    .restore
                    .remove(&write.target)
                    .unwrap_or_else(|| writes.saved.get(&write.target).cloned().flatten());
                let chat = match &write.target {
                    Target::Level(model) => {
                        writes.chat.remove(model).map(|chat| (model.clone(), chat))
                    }
                    Target::Setting(_) => None,
                };
                if let Some(panel) = &mut self.pi_settings.panel {
                    panel.show(&write.target, restore.as_deref());
                }
                if write.target == Target::Setting(Setting::TuiMode) {
                    // Only fullscreen has a search to lose.
                    self.search = None;
                }
                self.apply_pi_setting(&write.target, restore.as_deref());
                self.status = match refusal {
                    PreferenceRefusal::Changed => CHANGED_ELSEWHERE.into(),
                    PreferenceRefusal::Failed(reason) => {
                        format!("Could not save settings: {}", safe_text(&reason))
                    }
                };
                // The chat's level reverts too, now or after the receipt of
                // the chat change the level made.
                if chat.is_some() {
                    self.pi_settings.revert = chat;
                    self.revert_chat_level(actions);
                }
            }
        }
        self.start_pi_write();
    }
}

fn write_stopped() -> PreferenceRefusal {
    PreferenceRefusal::Failed("the settings write stopped".into())
}

mod levels;
#[cfg(test)]
mod tests;
