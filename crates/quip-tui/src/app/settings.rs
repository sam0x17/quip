mod agents;
mod theme;

use super::dialog::safe_line;
use crate::{
    editor::Editor,
    settings::{Draft, ModelSummary, SaveControl, SaveStatus, Session, Snapshot, Source},
    theme::{
        Appearance,
        registry::{Registry, SYSTEM},
    },
    transcript::safe_text,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_runtime::RuntimePaths;
use quip_types::DisplayProfile;
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::{collections::HashSet, num::NonZeroU32, path::PathBuf, sync::Arc};
use tokio::sync::{oneshot, watch};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const SELECT_HINT: &[(&str, &str)] = &[
    ("↑↓", "navigate"),
    ("enter", "select"),
    ("escape/ctrl+c", "cancel"),
];
const EDIT_HINT: &[(&str, &str)] = &[
    ("enter", "submit"),
    ("shift+enter", "newline"),
    ("escape/ctrl+c", "cancel"),
];
const INPUT_HINT: &[(&str, &str)] = &[("enter", "submit"), ("escape/ctrl+c", "cancel")];
const MODEL_TITLE: &str = "Model for all Quip agents";
const INSTANCE_TITLE: &str = "Separate model copies in RAM";
const IDLE_TITLE: &str = "Idle seconds before unloading (0 keeps models loaded)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    Stay,
    Close,
}

pub(super) struct Outcome {
    pub message: String,
    pub close: bool,
    pub profile: Option<DisplayProfile>,
}

/// What the Appearance page shows beside the draft, which the app fills in when the panel
/// opens.
pub(super) struct Context {
    /// The themes the Theme submenu offers, `system` first.
    pub(super) themes: Vec<String>,
    /// The terminal's appearance, which picks the theme of a `light/dark` pair.
    pub(super) terminal: Appearance,
    /// This run's `--use-theme`, which the terminal shows over the saved theme until a theme is
    /// saved.
    pub(super) run_theme: Option<String>,
    /// The keybinding file in use, or `None` for Pi's defaults.
    pub(super) keybindings: Option<PathBuf>,
    /// How many notes the keybinding file raised.
    pub(super) keybinding_issues: usize,
}

impl Default for Context {
    fn default() -> Self {
        Self {
            themes: Registry::default()
                .names()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            terminal: Appearance::Dark,
            run_theme: None,
            keybindings: None,
            keybinding_issues: 0,
        }
    }
}

/// The Appearance page's rows, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AppearanceRow {
    Theme,
    ShowThinking,
    ExpandTools,
    /// Read only: the keybinding file is edited by hand.
    Keybindings,
    Back,
}

const APPEARANCE_ROWS: [AppearanceRow; 5] = [
    AppearanceRow::Theme,
    AppearanceRow::ShowThinking,
    AppearanceRow::ExpandTools,
    AppearanceRow::Keybindings,
    AppearanceRow::Back,
];

pub(super) struct Modal {
    path: PathBuf,
    session: Arc<dyn Session>,
    models: Vec<ModelSummary>,
    max_instances: Option<u32>,
    original: Draft,
    draft: Draft,
    selected: usize,
    main_selection: usize,
    agents_selection: usize,
    hit_rows: Vec<(usize, usize)>,
    pub(super) body_origin: i64,
    mode: Mode,
    external_alias: Option<String>,
    error: Option<String>,
    result: Option<PendingSave>,
    context: Context,
    /// Whether a theme was chosen in the Theme submenu, even the saved one. Saving then ends
    /// `--use-theme`, as choosing a theme in Pi's submenu does.
    theme_chosen: bool,
}

struct PendingSave {
    result: oneshot::Receiver<Outcome>,
    control: SaveControl,
    progress: watch::Receiver<SaveStatus>,
}

impl Drop for PendingSave {
    fn drop(&mut self) {
        self.control.cancel();
    }
}

enum Mode {
    Main,
    Model,
    Instances,
    Unavailable(&'static str, &'static str),
    Appearance,
    Theme(Box<theme::Menu>),
    Agents(agents::Page),
    Edit(Box<Edit>),
}

#[derive(Clone, Copy)]
enum Field {
    Prompt,
    Directories,
    ModelAlias,
    IdleTimeout,
    AgentLimit(agents::Limit),
}

struct Edit {
    field: Field,
    initial: String,
    editor: Editor,
}

impl Field {
    fn title(self) -> String {
        match self {
            Self::Prompt => {
                "System instructions appended to Quip's default prompt (empty restores default)"
            }
            Self::Directories => "Additional skill directories, one absolute path per line",
            Self::ModelAlias => "Model alias served by the external inference backend",
            Self::IdleTimeout => IDLE_TITLE,
            Self::AgentLimit(limit) => return limit.title(),
        }
        .into()
    }

    fn single_line(self) -> bool {
        matches!(
            self,
            Self::ModelAlias | Self::IdleTimeout | Self::AgentLimit(_)
        )
    }
}

impl Modal {
    pub(super) fn open(
        source: &dyn Source,
        paths: &RuntimePaths,
        profile: Option<&DisplayProfile>,
    ) -> Result<Self, String> {
        let Snapshot {
            draft,
            models,
            max_instances,
            session,
            theme_paths: _,
        } = source.open(paths)?;
        Ok(Self {
            path: paths.config.join("settings.toml"),
            original: draft.clone(),
            draft,
            models,
            max_instances,
            session,
            selected: 0,
            main_selection: 0,
            agents_selection: 0,
            hit_rows: Vec::new(),
            body_origin: 0,
            mode: Mode::Main,
            external_alias: profile.map(|profile| profile.model.clone()),
            error: None,
            result: None,
            context: Context::default(),
            theme_chosen: false,
        })
    }

    /// Show the app's themes, terminal appearance, `--use-theme` and keybinding file on the
    /// Appearance page.
    pub(super) fn set_context(&mut self, context: Context) {
        self.context = context;
    }

    pub(super) fn open_appearance(&mut self) {
        self.selected = 9;
        self.show(Mode::Appearance);
    }

    pub(super) fn changed_appearance(&self) -> Option<quip_types::Appearance> {
        (self.draft.appearance != self.original.appearance).then(|| self.draft.appearance.clone())
    }

    /// The theme setting the terminal shows while the panel is open: the Theme submenu's
    /// highlight once it has moved, else a theme chosen in this panel and not saved yet.
    pub(super) fn theme_preview(&self) -> Option<String> {
        if let Mode::Theme(menu) = &self.mode
            && let Some(preview) = menu.preview()
        {
            return Some(preview.to_owned());
        }
        self.theme_chosen.then(|| self.theme_setting().to_owned())
    }

    /// The theme setting chosen in this panel's Theme submenu, with `None` inside for
    /// `system`, or `None` when no theme was chosen and a save leaves the theme alone.
    pub(super) fn chosen_theme(&self) -> Option<Option<String>> {
        self.theme_chosen
            .then(|| self.draft.appearance.theme.clone())
    }

    /// The draft's theme setting, `system` without one, as Pi's `getThemeSelection() ||
    /// SYSTEM_THEME_NAME`.
    fn theme_setting(&self) -> &str {
        self.draft
            .appearance
            .theme
            .as_deref()
            .filter(|theme| !theme.is_empty())
            .unwrap_or(SYSTEM)
    }

    /// `Theme: <setting>`, and ` (this run: <name>)` while `--use-theme` names another.
    fn theme_label(&self) -> String {
        let setting = self.theme_setting();
        let mut label = format!("Theme: {}", safe_line(setting));
        if let Some(run) = self
            .context
            .run_theme
            .as_deref()
            .filter(|run| *run != setting)
        {
            label.push_str(&format!(" (this run: {})", safe_line(run)));
        }
        label
    }

    /// `Keybindings: <file>` with ` (<n> issues)` when it has any, or `Keybindings: defaults`.
    fn keybindings_label(&self) -> String {
        let file = self.context.keybindings.as_deref().map_or_else(
            || "defaults".into(),
            |path| safe_line(&super::theme_conflicts::display(path)),
        );
        match self.context.keybinding_issues {
            0 => format!("Keybindings: {file}"),
            1 => format!("Keybindings: {file} (1 issue)"),
            issues => format!("Keybindings: {file} ({issues} issues)"),
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.result.is_some()
    }

    pub(super) fn progress_changed(&mut self) -> bool {
        self.result.as_mut().is_some_and(|save| {
            if save.progress.has_changed().unwrap_or(false) {
                save.progress.borrow_and_update();
                true
            } else {
                false
            }
        })
    }

    pub(super) fn take_outcome(&mut self) -> Option<Outcome> {
        use oneshot::error::TryRecvError;
        let outcome = match self.result.as_mut()?.result.try_recv() {
            Ok(outcome) => outcome,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Closed) => Outcome {
                message: "Settings operation stopped. Inspect the saved revision before retrying."
                    .into(),
                close: false,
                profile: None,
            },
        };
        self.result = None;
        if !outcome.close {
            self.error = Some(outcome.message.clone());
        }
        Some(outcome)
    }

    pub(super) fn click(&mut self, row: u16) -> Effect {
        let Ok(relative) = usize::try_from(i64::from(row) - self.body_origin) else {
            return Effect::Stay;
        };
        if let Some(&(_, index)) = self.hit_rows.iter().find(|(y, _)| *y == relative) {
            if self.result.is_none()
                && let Mode::Theme(menu) = &mut self.mode
            {
                let outcome = menu.click(index);
                self.theme_outcome(outcome);
                return Effect::Stay;
            }
            self.selected = index;
            return self.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        }
        Effect::Stay
    }

    /// One mouse wheel step. Pi's theme lists move without wrapping; the other pages take it
    /// as an arrow key.
    pub(super) fn wheel(&mut self, down: bool) -> Effect {
        if self.result.is_none()
            && let Mode::Theme(menu) = &mut self.mode
        {
            menu.wheel(down);
            return Effect::Stay;
        }
        let code = if down { KeyCode::Down } else { KeyCode::Up };
        self.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Effect {
        let controls = key.modifiers;
        let cancel = key.code == KeyCode::Esc
            || (controls.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c'));
        if let Some(save) = &self.result {
            if cancel {
                save.control.cancel();
            }
            return Effect::Stay;
        }
        self.error = None;
        if let Mode::Theme(menu) = &mut self.mode {
            let outcome = menu.key(key);
            self.theme_outcome(outcome);
            return Effect::Stay;
        }
        if cancel {
            if matches!(self.mode, Mode::Main) {
                return Effect::Close;
            }
            self.back();
            return Effect::Stay;
        }
        if let Mode::Edit(edit) = &mut self.mode {
            if super::input::dialog_key(&mut edit.editor, key, edit.field.single_line()) {
                self.finish_edit();
            }
            return Effect::Stay;
        }

        let choose = matches!(key.code, KeyCode::Enter | KeyCode::Char('\n'));
        let step = match key.code {
            KeyCode::Up | KeyCode::Char('k') => -1,
            KeyCode::Down | KeyCode::Char('j') => 1,
            _ => 0,
        };
        let size = match self.mode {
            Mode::Main => 14,
            Mode::Agents(page) => page.len(),
            Mode::Model => self.model_choice_count(),
            Mode::Instances => self.max_instances.unwrap_or_default() as usize,
            Mode::Appearance => APPEARANCE_ROWS.len(),
            Mode::Unavailable(..) => 1,
            Mode::Theme(_) | Mode::Edit(_) => unreachable!(),
        };
        self.selected = self
            .selected
            .saturating_add_signed(step)
            .min(size.saturating_sub(1));
        // Keep focus on a checkbox after changing it, including on repeated Space.
        if choose || (key.code == KeyCode::Char(' ') && controls.is_empty()) {
            if matches!(self.mode, Mode::Agents(agents::Page::Permissions)) && self.agent_toggle() {
                return Effect::Stay;
            }
            let appearance = &mut self.draft.appearance;
            let toggle = match (&self.mode, self.selected) {
                (Mode::Main, 3) => self.draft.lightpanda.as_mut(),
                (Mode::Main, 5) => Some(&mut self.draft.skills_enabled),
                (Mode::Main, 6) => Some(&mut self.draft.codex_skills),
                (Mode::Main, 7) => Some(&mut self.draft.claude_skills),
                (Mode::Main, 11) => Some(&mut self.draft.auto_update),
                (Mode::Appearance, row) => match APPEARANCE_ROWS[row] {
                    AppearanceRow::ShowThinking => Some(&mut appearance.hide_thinking),
                    AppearanceRow::ExpandTools => Some(&mut appearance.expand_tool_output),
                    _ => None,
                },
                _ => None,
            };
            if let Some(value) = toggle {
                *value = !*value;
                return Effect::Stay;
            }
        }
        if !choose {
            return Effect::Stay;
        }

        match self.mode {
            Mode::Main => match self.selected {
                0 if self.model_choice_count() == 0 => self.show(Mode::Unavailable(
                    MODEL_TITLE,
                    "No inference model is available.",
                )),
                0 => self.show(Mode::Model),
                1 => self.open_instance_picker(),
                2 if self.draft.managed_omlx.is_some() => self.edit(Field::IdleTimeout),
                2 => self.show(Mode::Unavailable(
                    IDLE_TITLE,
                    self.unmanaged_hint(
                        "Idle unloading is controlled by the external inference backend.",
                    ),
                )),
                3 => self.show(Mode::Unavailable(
                    "Enable Lightpanda web search and browsing",
                    "Configure the Lightpanda executable in settings.toml.",
                )),
                4 => self.edit(Field::Prompt),
                8 => self.edit(Field::Directories),
                9 => self.open_appearance(),
                10 => self.show(Mode::Agents(agents::Page::Permissions)),
                12 => self.save(),
                13 => return Effect::Close,
                _ => unreachable!(),
            },
            Mode::Model if self.draft.managed_omlx.is_some() => {
                let mut candidate = self.draft.clone();
                candidate.model_alias = Some(self.models[self.selected].id.into());
                self.accept_edit(candidate);
            }
            Mode::Model if self.edit_external_alias() && self.selected == self.models.len() => {
                self.edit(Field::ModelAlias);
            }
            Mode::Model => {
                let model = self.models[self.selected].id;
                self.error = Some(format!(
                    "On Apple Silicon, run `quip setup --model {model}` to activate managed oMLX."
                ));
            }
            Mode::Instances => {
                let mut candidate = self.draft.clone();
                candidate.managed_omlx.as_mut().unwrap().instances =
                    NonZeroU32::new(self.selected as u32 + 1).unwrap();
                self.accept_edit(candidate);
            }
            Mode::Appearance => match APPEARANCE_ROWS[self.selected] {
                AppearanceRow::Theme => {
                    let menu = theme::Menu::open(
                        self.theme_setting(),
                        self.context.themes.clone(),
                        self.context.terminal,
                    );
                    self.show(Mode::Theme(Box::new(menu)));
                }
                AppearanceRow::Keybindings => {}
                AppearanceRow::Back => self.show(Mode::Main),
                AppearanceRow::ShowThinking | AppearanceRow::ExpandTools => unreachable!(),
            },
            Mode::Agents(page) => self.select_agent_option(page),
            Mode::Unavailable(..) => self.show(Mode::Main),
            Mode::Theme(_) | Mode::Edit(_) => unreachable!(),
        }
        Effect::Stay
    }

    /// Act on what the Theme submenu returned. A chosen theme goes into the draft, `system`
    /// as no setting, and the page returns to its Theme row, as Pi's `SettingsList` does.
    fn theme_outcome(&mut self, outcome: theme::Outcome) {
        match outcome {
            theme::Outcome::Stay => {}
            theme::Outcome::Cancel => self.show(Mode::Appearance),
            theme::Outcome::Choose(setting) => {
                let mut candidate = self.draft.clone();
                candidate.appearance.theme = (setting != SYSTEM).then_some(setting);
                if let Err(error) = self.session.validate(&candidate) {
                    self.error = Some(error);
                    return;
                }
                self.draft = candidate;
                self.theme_chosen = true;
                self.show(Mode::Appearance);
            }
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Mode::Edit(edit) = &mut self.mode {
            if edit.field.single_line() && text.contains(['\r', '\n']) {
                self.error = Some(match edit.field {
                    Field::IdleTimeout | Field::AgentLimit(_) => {
                        "Enter a number on one line.".into()
                    }
                    _ => "Enter a single model alias.".into(),
                });
            } else if let Err(error) = edit.editor.insert(text) {
                self.error = Some(error.to_string());
            } else {
                self.error = None;
            }
        }
    }

    fn back(&mut self) {
        let parent = match &self.mode {
            Mode::Agents(agents::Page::Files | agents::Page::Workspace) => {
                Mode::Agents(agents::Page::Permissions)
            }
            Mode::Edit(edit) if matches!(edit.field, Field::AgentLimit(_)) => {
                Mode::Agents(agents::Page::Permissions)
            }
            Mode::Theme(_) => Mode::Appearance,
            _ => Mode::Main,
        };
        self.show(parent);
    }

    fn show(&mut self, mode: Mode) {
        if matches!(self.mode, Mode::Main) {
            self.main_selection = self.selected;
            self.agents_selection = 0;
        } else if matches!(self.mode, Mode::Agents(agents::Page::Permissions)) {
            self.agents_selection = self.selected;
        }
        self.selected = match mode {
            Mode::Main => self.main_selection,
            Mode::Agents(page) => page.selected(self.draft.agents, self.agents_selection),
            Mode::Model if self.draft.managed_omlx.is_some() => self
                .models
                .iter()
                .position(|model| Some(model.id) == self.model_alias())
                .unwrap_or(0),
            Mode::Instances => self
                .draft
                .managed_omlx
                .map_or(0, |m| m.instances.get() as usize - 1)
                .min(self.max_instances.unwrap_or(1).saturating_sub(1) as usize),
            _ => 0,
        };
        self.mode = mode;
        self.hit_rows.clear();
    }

    fn open_instance_picker(&mut self) {
        let mode = match (self.draft.managed_omlx.is_some(), self.max_instances) {
            (false, _) => Mode::Unavailable(
                INSTANCE_TITLE,
                self.unmanaged_hint(
                    "Separate model copies are controlled by the external inference backend.",
                ),
            ),
            (true, None) => Mode::Unavailable(
                INSTANCE_TITLE,
                "Could not determine the RAM limit for separate model instances.",
            ),
            (true, Some(0)) => Mode::Unavailable(
                INSTANCE_TITLE,
                "The managed oMLX profile requires at least 96 GiB of RAM.",
            ),
            (true, Some(_)) => Mode::Instances,
        };
        self.show(mode);
    }

    fn edit(&mut self, field: Field) {
        let value = match field {
            Field::Prompt => self.draft.system_prompt.clone(),
            Field::Directories => self
                .draft
                .additional_skill_dirs
                .iter()
                .map(|path| path.to_string_lossy())
                .collect::<Vec<_>>()
                .join("\n"),
            Field::ModelAlias => self.model_alias().unwrap_or_default().to_owned(),
            Field::IdleTimeout | Field::AgentLimit(_) => String::new(),
        };
        let mut editor = Editor::new();
        if let Err(error) = editor.set_text(&value) {
            self.error = Some(error.to_string());
            return;
        }
        self.show(Mode::Edit(Box::new(Edit {
            field,
            initial: editor.text().to_owned(),
            editor,
        })));
    }

    fn finish_edit(&mut self) {
        let Mode::Edit(edit) = &self.mode else {
            return;
        };
        let value = edit.editor.text();
        if value == edit.initial && !matches!(edit.field, Field::IdleTimeout | Field::AgentLimit(_))
        {
            self.show(Mode::Main);
            return;
        }
        let mut candidate = self.draft.clone();
        match edit.field {
            Field::Prompt => candidate.system_prompt = value.to_owned(),
            Field::Directories => {
                let mut seen = HashSet::new();
                candidate.additional_skill_dirs = value
                    .lines()
                    .map(str::trim)
                    .filter(|path| !path.is_empty() && seen.insert(*path))
                    .map(PathBuf::from)
                    .collect();
            }
            Field::ModelAlias => {
                candidate.model_alias = Some(value.trim().to_owned());
            }
            Field::AgentLimit(limit) => {
                if let Err(error) = limit.set(&mut candidate.agents, value) {
                    self.error = Some(error);
                    return;
                }
            }
            Field::IdleTimeout => {
                let value = value.trim();
                let Some(seconds) = value
                    .parse::<u32>()
                    .ok()
                    .filter(|_| value.bytes().all(|byte| byte.is_ascii_digit()))
                else {
                    self.error = Some("Enter idle seconds as a whole number.".into());
                    return;
                };
                candidate
                    .managed_omlx
                    .as_mut()
                    .unwrap()
                    .idle_timeout_seconds = seconds;
            }
        }
        self.accept_edit(candidate);
    }

    fn accept_edit(&mut self, candidate: Draft) {
        if let Err(error) = self.session.validate(&candidate) {
            self.error = Some(error);
            return;
        }
        self.draft = candidate;
        self.back();
    }

    fn model_alias(&self) -> Option<&str> {
        self.draft
            .model_alias
            .as_deref()
            .or(self.external_alias.as_deref())
    }

    fn unmanaged_hint(&self, external: &'static str) -> &'static str {
        if self.model_alias().is_some() {
            external
        } else {
            "Set up managed oMLX from the model picker first."
        }
    }

    fn edit_external_alias(&self) -> bool {
        self.draft.managed_omlx.is_none() && self.draft.model_alias.is_some()
    }

    fn model_choice_count(&self) -> usize {
        self.models.len() + usize::from(self.edit_external_alias())
    }

    fn model_options(&self) -> Vec<String> {
        let mut options: Vec<_> = self
            .models
            .iter()
            .map(|entry| {
                if self.draft.managed_omlx.is_none() {
                    return format!("Set up {}", entry.name);
                }
                let suffix = if self.original.model_alias.as_deref() == Some(entry.id) {
                    " (saved)"
                } else if self.draft.model_alias.as_deref() == Some(entry.id) {
                    " (selected)"
                } else {
                    ""
                };
                format!("{}{suffix}", entry.name)
            })
            .collect();
        if self.edit_external_alias() {
            options.push("Edit external model alias".into());
        }
        options
    }

    fn main_options(&self) -> Vec<String> {
        let dirty = self.original != self.draft;
        let model = self.model_alias().unwrap_or("none");
        let model_label = if self.draft.managed_omlx.is_some() {
            let name = self
                .models
                .iter()
                .find(|entry| entry.id == model)
                .map_or(model, |entry| entry.name);
            format!("Model: {name}")
        } else if self.model_alias().is_some() {
            let active = self
                .external_alias
                .as_deref()
                .filter(|running| *running != model)
                .map_or_else(String::new, |running| format!(" (running: {running})"));
            format!("External model: {model}{active}")
        } else {
            "Model: none".into()
        };
        let prompt = &self.draft.system_prompt;
        let prompt = if prompt.is_empty() {
            "none".into()
        } else {
            format!("{} characters", prompt.chars().count())
        };
        let (instances, idle) = match self.draft.managed_omlx {
            Some(managed) => {
                let limit = self
                    .max_instances
                    .map_or_else(|| "unknown".into(), |count| count.to_string());
                let idle = if managed.idle_timeout_seconds == 0 {
                    "never".into()
                } else {
                    format!("{} seconds", managed.idle_timeout_seconds)
                };
                (format!("{} (RAM limit {limit})", managed.instances), idle)
            }
            None => {
                let value = if self.model_alias().is_some() {
                    "external backend"
                } else {
                    "requires managed oMLX"
                };
                (value.into(), value.into())
            }
        };
        vec![
            model_label,
            format!("Separate model instances: {instances}"),
            format!("Unload after idle: {idle}"),
            self.draft.lightpanda.map_or_else(
                || "Lightpanda: not configured".into(),
                |enabled| checkbox("Lightpanda browsing", enabled),
            ),
            format!("System prompt additions: {prompt}"),
            checkbox("Skill discovery", self.draft.skills_enabled),
            checkbox("Codex skills", self.draft.codex_skills),
            checkbox("Claude skills", self.draft.claude_skills),
            format!(
                "Additional skill directories: {}",
                self.draft.additional_skill_dirs.len()
            ),
            "Appearance".into(),
            agents::Page::Permissions.title().into(),
            checkbox("Automatic Quip updates", self.draft.auto_update),
            if dirty {
                "Save and apply changes"
            } else {
                "Apply saved settings / reload resources"
            }
            .into(),
            if dirty {
                "Discard changes and close"
            } else {
                "Close"
            }
            .into(),
        ]
    }

    pub(super) fn rows(
        &mut self,
        width: u16,
        height: u16,
        accent: Style,
        muted: Style,
    ) -> (Vec<Line<'static>>, Option<(u16, u16)>) {
        self.hit_rows.clear();
        let mut rows = vec![Line::raw("")];
        let mut cursor = None;
        if let Some(save) = &self.result {
            let state = save.progress.borrow();
            match &*state {
                SaveStatus::Preparing => {
                    push_text(&mut rows, "Preparing settings...", " ", width, accent)
                }
                SaveStatus::Applying => push_text(
                    &mut rows,
                    "Applying shared Quip settings...",
                    " ",
                    width,
                    accent,
                ),
                SaveStatus::Cancelling => push_text(&mut rows, "Cancelling...", " ", width, muted),
                SaveStatus::Transfer {
                    phase,
                    percent,
                    detail,
                } => {
                    let model = self.draft.model_alias.as_deref().unwrap_or_default();
                    push_text(&mut rows, &format!("{phase} {model}"), " ", width, accent);
                    let cells = usize::from(width.saturating_sub(10).min(40));
                    let filled = cells * usize::from(*percent) / 100;
                    let bar = format!(
                        "[{}{}] {percent:>3}%",
                        "━".repeat(filled),
                        "─".repeat(cells - filled)
                    );
                    push_text(&mut rows, &bar, " ", width, accent);
                    push_text(&mut rows, detail, " ", width, muted);
                }
            }
            if matches!(*state, SaveStatus::Preparing | SaveStatus::Transfer { .. }) {
                rows.push(hint(&[("escape/ctrl+c", "cancel")], muted));
            }
        } else {
            match &self.mode {
                Mode::Main | Mode::Model | Mode::Instances | Mode::Appearance | Mode::Agents(_) => {
                    let options = match &self.mode {
                        Mode::Main => {
                            let title = if self.original == self.draft {
                                "Quip settings"
                            } else {
                                "Quip settings (unsaved changes)"
                            };
                            push_text(
                                &mut rows,
                                title,
                                " ",
                                width,
                                accent.add_modifier(Modifier::BOLD),
                            );
                            push_text(&mut rows, &self.path.to_string_lossy(), " ", width, muted);
                            self.main_options()
                        }
                        Mode::Model => {
                            push_text(
                                &mut rows,
                                if self.draft.managed_omlx.is_some() {
                                    MODEL_TITLE
                                } else if self.model_alias().is_some() {
                                    "External model and managed oMLX setup"
                                } else {
                                    "Managed oMLX setup"
                                },
                                " ",
                                width,
                                accent.add_modifier(Modifier::BOLD),
                            );
                            self.model_options()
                        }
                        Mode::Instances => {
                            push_text(
                                &mut rows,
                                INSTANCE_TITLE,
                                " ",
                                width,
                                accent.add_modifier(Modifier::BOLD),
                            );
                            (1..=self.max_instances.unwrap_or_default())
                                .map(|count| count.to_string())
                                .collect()
                        }
                        Mode::Agents(page) => {
                            push_text(
                                &mut rows,
                                page.title(),
                                " ",
                                width,
                                accent.add_modifier(Modifier::BOLD),
                            );
                            page.options(self.draft.agents)
                        }
                        Mode::Appearance => {
                            push_text(
                                &mut rows,
                                "Appearance",
                                " ",
                                width,
                                accent.add_modifier(Modifier::BOLD),
                            );
                            APPEARANCE_ROWS
                                .iter()
                                .map(|row| match row {
                                    AppearanceRow::Theme => self.theme_label(),
                                    AppearanceRow::ShowThinking => checkbox(
                                        "Show thinking",
                                        !self.draft.appearance.hide_thinking,
                                    ),
                                    AppearanceRow::ExpandTools => checkbox(
                                        "Expand tool output",
                                        self.draft.appearance.expand_tool_output,
                                    ),
                                    AppearanceRow::Keybindings => self.keybindings_label(),
                                    AppearanceRow::Back => "Back to settings".into(),
                                })
                                .collect()
                        }
                        _ => unreachable!(),
                    };
                    rows.push(Line::raw(""));
                    let selection_is_checkbox = [CHECKED, UNCHECKED]
                        .iter()
                        .any(|marker| options[self.selected].starts_with(marker));
                    let footer = if selection_is_checkbox {
                        let escape = if matches!(self.mode, Mode::Main) {
                            "cancel"
                        } else {
                            "back"
                        };
                        hint(
                            &[("↑↓", "move"), ("space/enter", "toggle"), ("esc", escape)],
                            muted,
                        )
                    } else {
                        hint(SELECT_HINT, muted)
                    };
                    // Reserve space for the position, controls, bottom padding and any error.
                    let error_height = self.error.as_ref().map_or(0, |error| {
                        let mut lines = Vec::new();
                        push_text(&mut lines, error, " ", width, muted);
                        1 + lines.len()
                    });
                    let available = usize::from(height)
                        .saturating_sub(rows.len() + 4 + error_height)
                        .max(1);
                    self.hit_rows = push_choices(
                        &mut rows,
                        &options,
                        self.selected,
                        width,
                        available,
                        accent,
                        muted,
                    );
                    rows.push(Line::raw(""));
                    rows.push(footer);
                }
                Mode::Theme(menu) => {
                    let error_height = self.error.as_ref().map_or(0, |error| {
                        let mut lines = Vec::new();
                        push_text(&mut lines, error, " ", width, muted);
                        1 + lines.len()
                    });
                    let room = usize::from(height).saturating_sub(2 + error_height);
                    let (lines, hits) = menu.rows(width, room);
                    let start = rows.len();
                    self.hit_rows = hits
                        .into_iter()
                        .map(|(row, index)| (start + row, index))
                        .collect();
                    rows.extend(lines);
                }
                Mode::Unavailable(title, explanation) => {
                    push_text(&mut rows, title, " ", width, accent);
                    rows.push(Line::raw(""));
                    push_text(&mut rows, explanation, " ", width, muted);
                    rows.push(Line::raw(""));
                    rows.push(hint(&[("escape/ctrl+c", "cancel")], muted));
                }
                Mode::Edit(edit) => {
                    push_text(&mut rows, &edit.field.title(), " ", width, accent);
                    rows.push(Line::raw(""));
                    let max_rows = height.saturating_sub(rows.len() as u16 + 6).clamp(1, 8);
                    let single = edit.field.single_line();
                    let width = width.saturating_sub(if single { 3 } else { 1 }).max(1);
                    let edit_view = edit
                        .editor
                        .display(width, if single { 1 } else { max_rows });
                    let start = rows.len() as u16;
                    for line in edit_view.lines {
                        rows.push(Line::raw(if single { format!("> {line}") } else { line }));
                    }
                    cursor = Some((
                        edit_view.cursor.0 + if single { 2 } else { 0 },
                        start + edit_view.cursor.1,
                    ));
                    rows.push(Line::raw(""));
                    let keys = if edit.field.single_line() {
                        INPUT_HINT
                    } else {
                        EDIT_HINT
                    };
                    rows.push(hint(keys, muted));
                }
            }
        }
        if let Some(error) = &self.error {
            rows.push(Line::raw(""));
            push_text(&mut rows, error, " ", width, muted);
        }
        rows.push(Line::raw(""));
        (rows, cursor)
    }

    fn save(&mut self) {
        let session = Arc::clone(&self.session);
        let draft = (self.draft != self.original).then(|| self.draft.clone());
        let (sender, receiver) = oneshot::channel();
        let (control, progress) = SaveControl::new();
        self.result = Some(PendingSave {
            result: receiver,
            control: control.clone(),
            progress,
        });
        tokio::spawn(async move {
            let outcome = match session.save_with_progress(draft, control).await {
                Ok(applied) => Outcome {
                    message: applied.message,
                    close: true,
                    profile: applied.profile,
                },
                Err(message) => Outcome {
                    message,
                    close: false,
                    profile: None,
                },
            };
            let _ = sender.send(outcome);
        });
    }
}

pub(super) fn input_hint(muted: Style) -> Line<'static> {
    hint(INPUT_HINT, muted)
}

fn hint(entries: &[(&'static str, &'static str)], muted: Style) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (index, &(key, action)) in entries.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(key, muted));
        spans.push(Span::raw(format!(" {action}")));
    }
    Line::from(spans)
}

fn push_text(rows: &mut Vec<Line<'static>>, text: &str, prefix: &str, width: u16, style: Style) {
    let body_width = usize::from(width).saturating_sub(prefix.width() + 1).max(1);
    let text = safe_text(text);
    for line in text.lines() {
        let mut rendered = prefix.to_owned();
        let mut used = 0;
        for grapheme in line.graphemes(true) {
            let columns = grapheme.width();
            if used + columns > body_width && used > 0 {
                rows.push(padded_text(rendered, style));
                rendered = " ".repeat(prefix.width());
                used = 0;
            }
            rendered.push_str(grapheme);
            used += columns;
        }
        rows.push(padded_text(rendered, style));
    }
}

const CHECKED: &str = "[✔]";
const UNCHECKED: &str = "[ ]";

fn checkbox(label: &str, checked: bool) -> String {
    let marker = if checked { CHECKED } else { UNCHECKED };
    format!("{marker}  {label}")
}

fn push_choices(
    rows: &mut Vec<Line<'static>>,
    options: &[String],
    selected: usize,
    width: u16,
    available: usize,
    accent: Style,
    muted: Style,
) -> Vec<(usize, usize)> {
    let mut hits = Vec::new();
    let label_width = options
        .iter()
        .filter_map(|option| option.split_once(": ").map(|(label, _)| label.width()))
        .max()
        .unwrap_or(0);
    let draw_option = |index: usize| {
        let (marker, style) = if index == selected {
            (" ▸ ", accent.add_modifier(Modifier::BOLD))
        } else {
            ("   ", Style::default())
        };
        let text = safe_text(&options[index]);
        if let Some((label, value)) = text.split_once(": ")
            && !value.contains('\n')
            && marker.width() + label_width + 3 + value.width() < usize::from(width)
        {
            return vec![Line::from(vec![
                Span::styled(marker, style),
                Span::styled(label.to_owned(), style),
                Span::raw(" ".repeat(label_width.saturating_sub(label.width()) + 3)),
                Span::styled(value.to_owned(), muted),
            ])];
        }
        let mut lines = Vec::new();
        push_text(&mut lines, &text, marker, width, style);
        lines
    };
    // Start with the focused item, then fit its neighbours using their wrapped heights.
    let mut first = selected;
    let mut last = selected;
    let mut choices = std::collections::VecDeque::from([draw_option(selected)]);
    let mut used = choices[0].len();
    while used < available {
        let prefer_up = selected - first <= last - selected;
        let mut grew = false;
        for above in [prefer_up, !prefer_up] {
            let candidate = if above {
                first.checked_sub(1)
            } else {
                (last + 1 < options.len()).then_some(last + 1)
            };
            let Some(index) = candidate else { continue };
            let lines = draw_option(index);
            if used + 1 + lines.len() > available {
                continue;
            }
            used += 1 + lines.len();
            if above {
                first = index;
                choices.push_front(lines);
            } else {
                last = index;
                choices.push_back(lines);
            }
            grew = true;
            break;
        }
        if !grew {
            break;
        }
    }
    for (i, option) in choices.into_iter().enumerate() {
        if i > 0 {
            rows.push(Line::default());
        }
        for line in option.into_iter().take(available) {
            hits.push((rows.len(), first + i));
            rows.push(line);
        }
    }
    if first != 0 || last + 1 != options.len() {
        rows.push(Line::styled(
            format!("   {} / {}", selected + 1, options.len()),
            muted,
        ));
    }
    hits
}

fn padded_text(text: String, style: Style) -> Line<'static> {
    match text.strip_prefix(' ') {
        Some(content) => Line::from(vec![
            Span::raw(" "),
            Span::styled(content.to_owned(), style),
        ]),
        None => Line::styled(text, style),
    }
}

/// A modal over a fixture settings file, for other tests of the app.
#[cfg(test)]
pub(super) fn test_modal() -> Modal {
    tests::fixture(false).1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Applied, ManagedOmlxDraft, SaveFuture};
    use std::sync::Mutex;

    pub(super) struct Host {
        initial: Draft,
        max_instances: Option<u32>,
        session: Arc<HostSession>,
    }

    struct HostSession {
        saved: Mutex<Vec<Option<Draft>>>,
        fail: bool,
    }

    impl Source for Host {
        fn open(&self, _paths: &RuntimePaths) -> Result<Snapshot, String> {
            Ok(Snapshot {
                draft: self.initial.clone(),
                models: vec![
                    ModelSummary {
                        id: "qwen4-abliterated",
                        name: "Qwen4 35B A3B Uncensored (8-bit)",
                    },
                    ModelSummary {
                        id: "qwen4-standard",
                        name: "Qwen4 35B A3B Standard (8-bit)",
                    },
                ],
                max_instances: self.max_instances,
                session: self.session.clone(),
                theme_paths: Vec::new(),
            })
        }
    }

    impl Session for HostSession {
        fn validate(&self, draft: &Draft) -> Result<(), String> {
            if draft
                .additional_skill_dirs
                .iter()
                .any(|path| path.is_relative())
            {
                return Err("Skill directories must be absolute.".into());
            }
            Ok(())
        }

        fn save(self: Arc<Self>, draft: Option<Draft>) -> SaveFuture {
            Box::pin(async move {
                self.saved.lock().unwrap().push(draft);
                if self.fail {
                    return Err("Settings changed elsewhere.".into());
                }
                Ok(Applied {
                    message: "Settings saved. Application pending.".into(),
                    profile: None,
                })
            })
        }
    }

    pub(super) fn fixture(fail: bool) -> (Host, Modal) {
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let host = Host {
            initial: Draft {
                model_alias: Some("local-qwen4".into()),
                system_prompt: "one\tline".into(),
                skills_enabled: true,
                codex_skills: true,
                claude_skills: true,
                ..Draft::default()
            },
            max_instances: None,
            session: Arc::new(HostSession {
                saved: Mutex::new(Vec::new()),
                fail,
            }),
        };
        let modal = Modal::open(&host, &paths, None).unwrap();
        (host, modal)
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn select(modal: &mut Modal, index: usize) {
        let step = if index < modal.selected {
            KeyCode::Up
        } else {
            KeyCode::Down
        };
        for _ in 0..index.abs_diff(modal.selected) {
            assert_eq!(modal.key(key(step)), Effect::Stay);
        }
        assert_eq!(modal.key(key(KeyCode::Enter)), Effect::Stay);
    }

    #[test]
    fn settings_separates_rows_and_preserves_the_external_alias() {
        let (host, mut modal) = fixture(false);
        let (rows, cursor) = modal.rows(100, 32, Style::default(), Style::default());
        assert!(cursor.is_none());
        let text = rows
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();
        assert_eq!(text[1], " Quip settings");
        assert_eq!(text[2], " /quip-test-config/settings.toml");
        assert!(text[4].starts_with(" ▸ External model") && text[4].ends_with("local-qwen4"));
        assert_eq!(text[5], "");
        assert!(text[6].contains("Separate model instances"));
        assert!(text.iter().any(|row| row.contains("[✔]  Codex skills")));
        select(&mut modal, 0);
        assert_eq!(modal.model_options().len(), 3);
        modal.key(key(KeyCode::Enter));
        assert!(modal.draft == host.initial);
        assert!(
            modal
                .error
                .as_deref()
                .unwrap()
                .contains("quip setup --model qwen4-abliterated")
        );
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Stay);
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Close);
    }

    #[test]
    fn managed_picker_edits_the_catalog_ram_slots_and_idle_input() {
        let (mut host, _) = fixture(false);
        host.initial.model_alias = Some("qwen4-abliterated".into());
        host.initial.managed_omlx = Some(ManagedOmlxDraft {
            instances: NonZeroU32::MIN,
            idle_timeout_seconds: 900,
        });
        host.max_instances = Some(3);
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let mut modal = Modal::open(&host, &paths, None).unwrap();
        assert_eq!(
            modal.main_options()[1],
            "Separate model instances: 1 (RAM limit 3)"
        );
        assert_eq!(modal.main_options()[2], "Unload after idle: 900 seconds");

        select(&mut modal, 0);
        assert_eq!(modal.model_options().len(), 2);
        assert!(modal.model_options()[0].ends_with(" (saved)"));
        select(&mut modal, 1);
        assert_eq!(modal.draft.model_alias.as_deref(), Some("qwen4-standard"));
        assert!(modal.model_options()[0].ends_with(" (saved)"));
        assert!(modal.model_options()[1].ends_with(" (selected)"));

        select(&mut modal, 1);
        let (rows, _) = modal.rows(100, 32, Style::default(), Style::default());
        let labels: Vec<_> = rows.into_iter().map(|line| line.to_string()).collect();
        assert_eq!(&labels[3..8], [" ▸ 1", "", "   2", "", "   3"]);
        select(&mut modal, 8);
        assert_eq!(modal.draft.managed_omlx.unwrap().instances.get(), 3);

        select(&mut modal, 2);
        let (rows, cursor) = modal.rows(100, 32, Style::default(), Style::default());
        assert_eq!(rows[3].to_string(), "> ");
        assert_eq!(cursor, Some((2, 3)));
        assert_eq!(rows[5].to_string(), " enter submit  escape/ctrl+c cancel");
        modal.paste("+60");
        modal.key(key(KeyCode::Enter));
        assert!(matches!(modal.mode, Mode::Edit(_)));
        assert!(modal.error.is_some());
        modal.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(modal.draft.managed_omlx.unwrap().idle_timeout_seconds, 900);

        select(&mut modal, 2);
        modal.paste("0");
        modal.key(key(KeyCode::Enter));
        assert_eq!(modal.draft.managed_omlx.unwrap().idle_timeout_seconds, 0);
        assert_eq!(modal.main_options()[2], "Unload after idle: never");
        assert!(host.session.saved.lock().unwrap().is_empty());
    }

    #[test]
    fn only_valid_edits_change_the_draft() {
        let (host, mut modal) = fixture(false);
        select(&mut modal, 4);
        modal.key(key(KeyCode::Enter));
        assert_eq!(modal.draft.system_prompt, host.initial.system_prompt);
        select(&mut modal, 8);
        modal.paste("relative/prompt");
        modal.key(key(KeyCode::Enter));
        assert!(modal.error.is_some());
        assert!(modal.draft.additional_skill_dirs.is_empty());
        modal.key(key(KeyCode::Esc));
        select(&mut modal, 6);
        assert!(!modal.draft.codex_skills);
        assert!(host.session.saved.lock().unwrap().is_empty());
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Close);
    }

    #[test]
    fn configured_lightpanda_can_be_disabled_in_the_draft() {
        let (_, mut modal) = fixture(false);
        modal.original.lightpanda = Some(true);
        modal.draft.lightpanda = Some(true);
        select(&mut modal, 3);
        assert!(matches!(modal.mode, Mode::Main));
        assert_eq!(modal.selected, 3);
        assert_eq!(modal.draft.lightpanda, Some(false));
        assert_eq!(modal.main_options()[3], "[ ]  Lightpanda browsing");
        modal.key(key(KeyCode::Char(' ')));
        assert_eq!(modal.main_options()[3], "[✔]  Lightpanda browsing");
        assert_eq!(modal.original.lightpanda, Some(true));
    }

    #[test]
    fn agent_permissions_have_nested_navigation_and_keep_shell_within_file_access() {
        use quip_types::{AgentFileAccess, AgentPermissions, AgentWorkspaceChoice};
        let (host, mut modal) = fixture(false);
        select(&mut modal, 10);
        assert_eq!(modal.draft.agents.permissions, AgentPermissions::FULL);
        select(&mut modal, 0);
        assert_eq!(modal.selected, 2);
        select(&mut modal, 1);
        assert_eq!(modal.draft.agents.permissions.files, AgentFileAccess::Read);
        assert!(!modal.draft.agents.permissions.shell);
        select(&mut modal, 1);
        assert!(modal.error.is_some());
        assert!(!modal.draft.agents.permissions.shell);
        select(&mut modal, 0);
        select(&mut modal, 2);
        assert!(!modal.draft.agents.permissions.shell);
        select(&mut modal, 1);
        assert!(modal.draft.agents.permissions.shell);
        select(&mut modal, 2);
        assert!(!modal.draft.agents.permissions.browser);
        modal.rows(40, 18, Style::default(), Style::default());
        let (row, _) = *modal.hit_rows.iter().find(|(_, idx)| *idx == 3).unwrap();
        modal.click(row as u16);
        assert!(!modal.draft.agents.permissions.spawn);
        select(&mut modal, 6);
        assert_eq!(modal.selected, 0);
        select(&mut modal, 2);
        assert_eq!(
            modal.draft.agents.default_workspace,
            AgentWorkspaceChoice::Research
        );
        assert_eq!(modal.selected, 6);
        select(&mut modal, 6);
        assert_eq!(modal.selected, 2);
        modal.key(key(KeyCode::Esc));
        assert_eq!(modal.selected, 6);
        // One-turn answers for paused chats toggle in place.
        use quip_types::PausedRootMail;
        assert_eq!(modal.draft.agents.mail.paused_root, PausedRootMail::Hold);
        select(&mut modal, 7);
        assert_eq!(modal.draft.agents.mail.paused_root, PausedRootMail::OneTurn);
        assert_eq!(modal.selected, 7);
        modal.key(key(KeyCode::Char(' ')));
        assert_eq!(modal.draft.agents.mail.paused_root, PausedRootMail::Hold);
        modal.key(key(KeyCode::Esc));
        assert_eq!(modal.selected, 10);
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Close);
        assert!(host.session.saved.lock().unwrap().is_empty());
    }

    #[test]
    fn agent_limits_validate_before_returning_to_the_focused_row() {
        let (_, mut modal) = fixture(false);
        select(&mut modal, 10);
        for (row, invalid, valid) in [(4, "65", "64"), (5, "0", "16")] {
            select(&mut modal, row);
            let original = modal.draft.agents;
            modal.paste(invalid);
            modal.key(key(KeyCode::Enter));
            assert!(modal.error.is_some());
            assert_eq!(modal.draft.agents, original);
            modal.key(key(KeyCode::Esc));
            assert_eq!(modal.selected, row);
            select(&mut modal, row);
            modal.paste(valid);
            modal.key(key(KeyCode::Enter));
            assert_eq!(modal.selected, row);
            assert!(!matches!(modal.mode, Mode::Edit(_)));
        }
        assert_eq!(modal.draft.agents.max_fan_out.get(), 64);
        assert_eq!(modal.draft.agents.max_depth.get(), 16);
    }

    #[test]
    fn keyboard_and_mouse_toggle_automatic_updates_on_the_focused_row() {
        let (_, mut modal) = fixture(false);
        modal.draft.auto_update = true;
        modal.original.auto_update = true;
        select(&mut modal, 11);
        assert_eq!(modal.main_options()[11], "[ ]  Automatic Quip updates");
        modal.key(key(KeyCode::Char(' ')));
        assert_eq!(modal.main_options()[11], "[✔]  Automatic Quip updates");

        modal.rows(40, 18, Style::default(), Style::default());
        let &(row, _) = modal
            .hit_rows
            .iter()
            .find(|(_, index)| *index == 11)
            .unwrap();
        assert_eq!(modal.click(row as u16), Effect::Stay);
        assert_eq!(modal.selected, 11);
        assert!(!modal.draft.auto_update);
        assert!(modal.original.auto_update);
    }

    #[test]
    fn appearance_lists_the_theme_toggles_and_the_keybinding_file_by_name() {
        let (_, mut modal) = fixture(false);
        modal.open_appearance();
        let shown = |modal: &mut Modal| -> Vec<String> {
            modal
                .rows(100, 32, Style::default(), Style::default())
                .0
                .iter()
                .map(|line| line.to_string().trim_end().to_owned())
                .filter(|line| !line.is_empty())
                .collect()
        };
        assert_eq!(
            shown(&mut modal),
            [
                " Appearance",
                " ▸ Theme         system",
                "   [✔]  Show thinking",
                "   [ ]  Expand tool output",
                "   Keybindings   defaults",
                "   Back to settings",
                " ↑↓ navigate  enter select  escape/ctrl+c cancel",
            ]
        );
        for (file, issues, label) in [
            (
                Some("/quip-test-config/keybindings.toml"),
                2,
                "/quip-test-config/keybindings.toml (2 issues)",
            ),
            (
                Some("/quip-test-config/keybindings.json"),
                1,
                "/quip-test-config/keybindings.json (1 issue)",
            ),
            (
                Some("/pi/agent/keybindings\u{1b}[2J.json"),
                0,
                "/pi/agent/keybindings.json",
            ),
            (None, 3, "defaults (3 issues)"),
        ] {
            modal.set_context(Context {
                keybindings: file.map(PathBuf::from),
                keybinding_issues: issues,
                ..Context::default()
            });
            let rows = shown(&mut modal);
            assert_eq!(rows[4], format!("   Keybindings   {label}"), "{rows:?}");
        }
        // The keybinding row is read only, and the toggles keep their rows.
        select(&mut modal, 3);
        assert!(matches!(modal.mode, Mode::Appearance));
        assert_eq!(modal.selected, 3);
        select(&mut modal, 1);
        assert!(modal.draft.appearance.hide_thinking);
        select(&mut modal, 2);
        assert!(modal.draft.appearance.expand_tool_output);
        select(&mut modal, 4);
        assert!(matches!(modal.mode, Mode::Main));
        assert_eq!(modal.selected, 9);

        // The app hands over the file its keymap came from and the notes it raised.
        let mut app = crate::app::tests::attached();
        let file = PathBuf::from("/quip-test-config/keybindings.toml");
        app.keybinding_file = Some(file.clone());
        app.keybinding_issues = vec!["\"app.sesion.new\": unknown keybinding action".into()];
        let context = app.settings_context();
        assert_eq!(context.keybindings, Some(file));
        assert_eq!(context.keybinding_issues, 1);
    }

    #[test]
    fn pending_transfer_renders_progress_and_escape_cancels_without_losing_the_draft() {
        let (_, mut modal) = fixture(false);
        modal.draft.model_alias = Some("qwen4-standard".into());
        let (control, progress) = SaveControl::new();
        let (sender, result) = oneshot::channel();
        modal.result = Some(PendingSave {
            control: control.clone(),
            progress,
            result,
        });
        control.transfer(
            "Downloading",
            25,
            "10 MiB/40 MiB  2 MiB/s  ETA 00:15".into(),
        );
        assert!(modal.progress_changed());
        assert!(!modal.progress_changed());
        let rows = modal.rows(60, 20, Style::default(), Style::default()).0;
        let screen: Vec<_> = rows.iter().map(ToString::to_string).collect();
        assert!(
            screen
                .iter()
                .any(|line| line.contains("Downloading qwen4-standard"))
        );
        assert!(
            screen
                .iter()
                .any(|line| line.contains("25%") && line.contains("━"))
        );
        assert!(screen.iter().any(|line| line.contains("ETA 00:15")));
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Stay);
        assert!(control.cancellation().is_cancelled());
        control.transfer("Verifying", 100, String::new());
        assert!(control.begin_apply().is_err());
        assert!(
            modal
                .rows(60, 20, Style::default(), Style::default())
                .0
                .iter()
                .any(|line| line.to_string().contains("Cancelling"))
        );
        assert!(
            sender
                .send(Outcome {
                    message: "Download cancelled.".into(),
                    close: false,
                    profile: None
                })
                .is_ok()
        );
        assert!(!modal.take_outcome().unwrap().close);
        assert_eq!(modal.draft.model_alias.as_deref(), Some("qwen4-standard"));
        assert_eq!(modal.error.as_deref(), Some("Download cancelled."));
    }

    #[test]
    fn closing_the_panel_cancels_staging_but_allows_a_started_activation_to_settle() {
        for applying in [false, true] {
            let (_, mut modal) = fixture(false);
            let (control, progress) = SaveControl::new();
            let (_sender, result) = oneshot::channel();
            modal.result = Some(PendingSave {
                control: control.clone(),
                progress,
                result,
            });
            if applying {
                control.begin_apply().unwrap();
                assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Stay);
                assert!(!control.cancellation().is_cancelled());
            }
            drop(modal);
            assert_eq!(control.cancellation().is_cancelled(), !applying);
        }
    }

    #[tokio::test]
    async fn outcome_distinguishes_a_saved_draft_from_a_conflict() {
        for fail in [false, true] {
            let (host, mut modal) = fixture(fail);
            modal.draft.codex_skills = false;
            select(&mut modal, 12);
            assert!(modal.pending());
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                loop {
                    if let Some(outcome) = modal.take_outcome() {
                        break outcome;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();

            assert!(!modal.pending());
            assert_eq!(outcome.close, !fail);
            assert!(outcome.profile.is_none());
            assert!(outcome.message.starts_with(if fail {
                "Settings changed"
            } else {
                "Settings saved"
            }));
            assert_eq!(
                modal.error.as_deref(),
                fail.then_some(outcome.message.as_str())
            );
            let saved = host.session.saved.lock().unwrap();
            assert_eq!(saved.len(), 1);
            assert!(saved[0].as_ref() == Some(&modal.draft));
        }
    }
}
