mod agents;

use crate::{
    editor::Editor,
    settings::{Draft, ModelSummary, SaveControl, SaveStatus, Session, Snapshot, Source},
    transcript::safe_text,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_runtime::RuntimePaths;
use quip_types::{DisplayProfile, TranscriptPreset};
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
    /// What a partial save wrote, which the modal counts as saved.
    saved: Option<Draft>,
    /// The appearance a partial save wrote, to show now: the modal stays
    /// open and no longer counts it as a change.
    pub appearance: Option<quip_types::Appearance>,
}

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
        })
    }

    pub(super) fn open_appearance(&mut self) {
        self.selected = 11;
        self.show(Mode::Appearance);
    }

    pub(super) fn changed_appearance(&self) -> Option<quip_types::Appearance> {
        (self.draft.appearance != self.original.appearance).then_some(self.draft.appearance)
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
        let mut outcome = match self.result.as_mut()?.result.try_recv() {
            Ok(outcome) => outcome,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Closed) => Outcome {
                message: "Settings operation stopped. Inspect the saved revision before retrying."
                    .into(),
                close: false,
                profile: None,
                saved: None,
                appearance: None,
            },
        };
        self.result = None;
        // The saved part is no longer an unsaved change; the rest stays in
        // the draft for a retry.
        if let Some(saved) = outcome.saved.take() {
            outcome.appearance =
                (saved.appearance != self.original.appearance).then_some(saved.appearance);
            self.original = saved;
        }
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
            self.selected = index;
            return self.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        }
        Effect::Stay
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
            Mode::Main => 16,
            Mode::Agents(page) => page.len(),
            Mode::Model => self.model_choice_count(),
            Mode::Instances => self.max_instances.unwrap_or_default() as usize,
            Mode::Appearance => 9,
            Mode::Unavailable(..) => 1,
            Mode::Edit(_) => unreachable!(),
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
            let toggle = match (&self.mode, self.selected) {
                (Mode::Main, 3) => self.draft.lightpanda.as_mut(),
                (Mode::Main, 5) => Some(&mut self.draft.skills_enabled),
                (Mode::Main, 6) => Some(&mut self.draft.codex_skills),
                (Mode::Main, 7) => Some(&mut self.draft.claude_skills),
                (Mode::Main, 8) => Some(&mut self.draft.user_skills),
                (Mode::Main, 9) => Some(&mut self.draft.project_skills),
                (Mode::Main, 13) => Some(&mut self.draft.auto_update),
                (Mode::Appearance, 0) => Some(&mut self.draft.appearance.hide_thinking),
                (Mode::Appearance, 1) => Some(&mut self.draft.appearance.expand_tool_output),
                (Mode::Appearance, 3) => Some(&mut self.draft.appearance.collapse.reads),
                (Mode::Appearance, 4) => Some(&mut self.draft.appearance.collapse.shell),
                (Mode::Appearance, 5) => Some(&mut self.draft.appearance.collapse.changes),
                (Mode::Appearance, 6) => Some(&mut self.draft.appearance.collapse.other),
                (Mode::Appearance, 7) => Some(&mut self.draft.appearance.collapse.mail),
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
                10 => self.edit(Field::Directories),
                11 => self.open_appearance(),
                12 => self.show(Mode::Agents(agents::Page::Permissions)),
                14 => self.save(),
                15 => return Effect::Close,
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
            // The preset row goes from compact to Pi 1.8 and back; custom
            // switches go to compact.
            Mode::Appearance if self.selected == 2 => {
                let appearance = &mut self.draft.appearance;
                appearance.apply(match appearance.preset() {
                    Some(TranscriptPreset::Compact) => TranscriptPreset::Pi,
                    Some(TranscriptPreset::Pi) | None => TranscriptPreset::Compact,
                });
            }
            Mode::Appearance => self.show(Mode::Main),
            Mode::Agents(page) => self.select_agent_option(page),
            Mode::Unavailable(..) => self.show(Mode::Main),
            Mode::Edit(_) => unreachable!(),
        }
        Effect::Stay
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
            checkbox("User skills", self.draft.user_skills),
            checkbox("Project skills", self.draft.project_skills),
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
        // Blank rows around the body that a transfer's notice takes when
        // the panel is short: first the one below, then the one above.
        let mut padding_taken = 0;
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
                    notices,
                } => {
                    let model = self.draft.model_alias.as_deref().unwrap_or_default();
                    let mut title = Vec::new();
                    push_text(&mut title, &format!("{phase} {model}"), " ", width, accent);
                    let cells = usize::from(width.saturating_sub(10).min(40));
                    let filled = cells * usize::from(*percent) / 100;
                    let bar = format!(
                        "[{}{}] {percent:>3}%",
                        "━".repeat(filled),
                        "─".repeat(cells - filled)
                    );
                    let mut progress = Vec::new();
                    push_text(&mut progress, &bar, " ", width, accent);
                    push_text(&mut progress, detail, " ", width, muted);
                    // The title, bar, detail and cancel hint always show,
                    // with any error; the notice gets the rest of `height`.
                    // The renderer drops the dock's top rows when it is
                    // taller than the screen, which would cut the title and
                    // then the start of the privacy notice.
                    let fixed = 2
                        + title.len()
                        + progress.len()
                        + 1
                        + error_height(self.error.as_deref(), width, muted);
                    let (notice, taken) = notice_rows(
                        notices,
                        width,
                        usize::from(height).saturating_sub(fixed),
                        2,
                        muted,
                    );
                    padding_taken = taken;
                    if padding_taken == 2 {
                        rows.clear();
                    }
                    rows.extend(title);
                    rows.extend(notice);
                    rows.extend(progress);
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
                            let appearance = self.draft.appearance;
                            let collapse = appearance.collapse;
                            let preset = match appearance.preset() {
                                Some(TranscriptPreset::Compact) => "compact",
                                Some(TranscriptPreset::Pi) => "Pi 1.8",
                                None => "custom",
                            };
                            vec![
                                checkbox("Show thinking", !appearance.hide_thinking),
                                checkbox("Expand tool output", appearance.expand_tool_output),
                                format!("Transcript: {preset}"),
                                checkbox("Collapse reads and searches", collapse.reads),
                                checkbox("Collapse shell commands", collapse.shell),
                                checkbox("Collapse edits and writes", collapse.changes),
                                checkbox("Collapse other tools", collapse.other),
                                checkbox("Collapse agent mail", collapse.mail),
                                "Back to settings".into(),
                            ]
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
                    let available = usize::from(height)
                        .saturating_sub(
                            rows.len() + 4 + error_height(self.error.as_deref(), width, muted),
                        )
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
        if padding_taken == 0 {
            rows.push(Line::raw(""));
        }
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
                    close: applied.retry.is_none(),
                    profile: applied.profile,
                    saved: applied.retry,
                    appearance: None,
                },
                Err(message) => Outcome {
                    message,
                    close: false,
                    profile: None,
                    saved: None,
                    appearance: None,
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

/// The rows `error` takes below the body, with the blank row before it.
fn error_height(error: Option<&str>, width: u16, muted: Style) -> usize {
    error.map_or(0, |error| {
        let mut lines = Vec::new();
        push_text(&mut lines, error, " ", width, muted);
        1 + lines.len()
    })
}

/// A transfer's `notices` in at most `budget` rows, and how many of the
/// body's `padding` blank rows they also take. The newest message comes
/// first: it may take the blank rows, and if even they are not enough it
/// keeps its first rows and ends in "…", so the privacy notice never loses
/// its first line to the messages before it. Earlier messages follow, newest
/// first, while each fits whole in what is left of `budget`, and keep their
/// order on screen.
fn notice_rows(
    notices: &[String],
    width: u16,
    budget: usize,
    padding: usize,
    style: Style,
) -> (Vec<Line<'static>>, usize) {
    let Some((newest, earlier)) = notices.split_last() else {
        return (Vec::new(), 0);
    };
    let mut last = Vec::new();
    push_words(&mut last, newest, " ", width, style);
    let room = (budget + padding).max(1);
    if last.len() > room {
        last.truncate(room);
        if let Some(row) = last.last_mut() {
            *row = ellipsized(&row.to_string(), width, style);
        }
    }
    let taken = last.len().saturating_sub(budget).min(padding);
    let mut left = budget.saturating_sub(last.len());
    let mut before = Vec::new();
    for notice in earlier.iter().rev() {
        let mut message = Vec::new();
        push_words(&mut message, notice, " ", width, style);
        if message.len() > left {
            break;
        }
        left -= message.len();
        before.push(message);
    }
    let mut rows: Vec<Line<'static>> = before.into_iter().rev().flatten().collect();
    rows.extend(last);
    (rows, taken)
}

/// The row `row`, which [`push_text`] laid out, cut to end in "…" within
/// `width`.
fn ellipsized(row: &str, width: u16, style: Style) -> Line<'static> {
    let body_width = usize::from(width).saturating_sub(2).max(1);
    let content = row.strip_prefix(' ').unwrap_or(row).trim_end();
    let mut kept = String::new();
    for grapheme in content.graphemes(true) {
        if kept.width() + grapheme.width() + 1 > body_width {
            break;
        }
        kept.push_str(grapheme);
    }
    padded_text(format!(" {}…", kept.trim_end()), style)
}

/// [`push_text`], breaking lines at spaces, so a command in the text stays
/// whole where it fits.
fn push_words(rows: &mut Vec<Line<'static>>, text: &str, prefix: &str, width: u16, style: Style) {
    let body_width = usize::from(width).saturating_sub(prefix.width() + 1).max(1);
    for line in safe_text(text).lines() {
        let mut current = String::new();
        for word in line.split_whitespace() {
            if !current.is_empty() && current.width() + 1 + word.width() > body_width {
                push_text(rows, &current, prefix, width, style);
                current.clear();
            }
            if !current.is_empty() {
                current.push(' ');
            }
            current.push_str(word);
        }
        push_text(rows, &current, prefix, width, style);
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
                    retry: None,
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
                user_skills: true,
                project_skills: true,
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
        let skills: Vec<_> = text
            .iter()
            .filter(|row| row.contains(" skills"))
            .map(|row| row.trim_start_matches([' ', '▸']).trim_end())
            .collect();
        assert_eq!(
            skills,
            [
                "[✔]  Codex skills",
                "[✔]  Claude skills",
                "[✔]  User skills",
                "[✔]  Project skills",
            ]
        );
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
        select(&mut modal, 10);
        modal.paste("relative/prompt");
        modal.key(key(KeyCode::Enter));
        assert!(modal.error.is_some());
        assert!(modal.draft.additional_skill_dirs.is_empty());
        modal.key(key(KeyCode::Esc));
        select(&mut modal, 6);
        assert!(!modal.draft.codex_skills);
        select(&mut modal, 8);
        assert!(!modal.draft.user_skills);
        assert_eq!(modal.main_options()[8], "[ ]  User skills");
        select(&mut modal, 9);
        assert!(!modal.draft.project_skills);
        assert_eq!(modal.main_options()[9], "[ ]  Project skills");
        assert!(modal.draft.claude_skills && modal.draft.skills_enabled);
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
        select(&mut modal, 12);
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
        assert_eq!(modal.selected, 12);
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Close);
        assert!(host.session.saved.lock().unwrap().is_empty());
    }

    #[test]
    fn agent_limits_validate_before_returning_to_the_focused_row() {
        let (_, mut modal) = fixture(false);
        select(&mut modal, 12);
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
        select(&mut modal, 13);
        assert_eq!(modal.main_options()[13], "[ ]  Automatic Quip updates");
        modal.key(key(KeyCode::Char(' ')));
        assert_eq!(modal.main_options()[13], "[✔]  Automatic Quip updates");

        modal.rows(40, 18, Style::default(), Style::default());
        let &(row, _) = modal
            .hit_rows
            .iter()
            .find(|(_, index)| *index == 13)
            .unwrap();
        assert_eq!(modal.click(row as u16), Effect::Stay);
        assert_eq!(modal.selected, 13);
        assert!(!modal.draft.auto_update);
        assert!(modal.original.auto_update);
    }

    #[test]
    fn the_transcript_preset_sets_thinking_and_every_switch_and_checkboxes_make_it_custom() {
        use quip_types::{Appearance, Collapse};
        let (_, mut modal) = fixture(false);
        select(&mut modal, 11);
        assert!(matches!(modal.mode, Mode::Appearance));
        let page = |modal: &mut Modal| -> Vec<String> {
            let (rows, _) = modal.rows(100, 32, Style::default(), Style::default());
            // Words only: choices align their values in columns.
            rows.into_iter()
                .map(|line| {
                    line.to_string()
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .filter(|row| row.contains("] ") || row.contains("Transcript"))
                .collect()
        };
        let shown = |modal: &mut Modal, expected: &[&str]| {
            let rows = page(modal);
            assert_eq!(rows.len(), expected.len(), "{rows:?}");
            for (row, expected) in rows.iter().zip(expected) {
                assert!(row.ends_with(expected), "{row:?} for {expected:?}");
            }
        };
        shown(
            &mut modal,
            &[
                "[ ] Show thinking",
                "[ ] Expand tool output",
                "Transcript compact",
                "[✔] Collapse reads and searches",
                "[✔] Collapse shell commands",
                "[✔] Collapse edits and writes",
                "[✔] Collapse other tools",
                "[✔] Collapse agent mail",
            ],
        );

        // Enter on the preset row: Pi 1.8 turns every switch off and shows
        // thinking, as Pi 1.8 draws its transcript.
        select(&mut modal, 2);
        assert_eq!(modal.draft.appearance, Appearance::pi());
        assert!(
            page(&mut modal)
                .iter()
                .any(|row| row.ends_with("Transcript Pi 1.8"))
        );
        assert!(modal.changed_appearance().is_some());

        // One switch on makes the values neither preset.
        modal.key(key(KeyCode::Down));
        modal.key(key(KeyCode::Char(' ')));
        assert_eq!(modal.selected, 3);
        assert!(modal.draft.appearance.collapse.reads);
        assert_eq!(modal.draft.appearance.preset(), None);
        assert!(
            page(&mut modal)
                .iter()
                .any(|row| row.ends_with("Transcript custom"))
        );

        // From custom, the preset row goes to compact, which keeps Ctrl+O's
        // starting state.
        modal.draft.appearance.expand_tool_output = true;
        select(&mut modal, 2);
        assert_eq!(
            modal.draft.appearance,
            Appearance {
                expand_tool_output: true,
                ..Appearance::default()
            }
        );
        assert_eq!(modal.draft.appearance.collapse, Collapse::default());

        // Each checkbox toggles its own switch.
        for (index, switch) in [
            (3, (|c: Collapse| c.reads) as fn(Collapse) -> bool),
            (4, |c| c.shell),
            (5, |c| c.changes),
            (6, |c| c.other),
            (7, |c| c.mail),
        ] {
            select(&mut modal, index);
            assert!(!switch(modal.draft.appearance.collapse), "row {index}");
            modal.key(key(KeyCode::Char(' ')));
            assert!(switch(modal.draft.appearance.collapse), "row {index}");
        }
        select(&mut modal, 8);
        assert!(matches!(modal.mode, Mode::Main));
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
                    profile: None,
                    saved: None,
                    appearance: None,
                })
                .is_ok()
        );
        assert!(!modal.take_outcome().unwrap().close);
        assert_eq!(modal.draft.model_alias.as_deref(), Some("qwen4-standard"));
        assert_eq!(modal.error.as_deref(), Some("Download cancelled."));
    }

    /// A short panel keeps its title, bar, countdown and hint, and gives up
    /// the messages before the privacy notice, then the blank rows, before
    /// any of the notice; the renderer cuts a taller dock from the top.
    #[test]
    fn a_short_panel_keeps_the_privacy_notice_and_drops_earlier_messages_first() {
        let (_, mut modal) = fixture(false);
        modal.draft.model_alias = Some("qwen4-standard".into());
        let (control, progress) = SaveControl::new();
        let (_sender, result) = oneshot::channel();
        modal.result = Some(PendingSave {
            control: control.clone(),
            progress,
            result,
        });
        control.transfer("Downloading", 3, "1.86 GB/62.06 GB".into());
        control.notice(
            "Hugging Face refused access to this model (HTTP 403). Looking for Qwen4 35B A3B Standard (8-bit) on Pirate Face…",
        );
        control.notice(
            "Found 28 of 28 files on Pirate Face in mlx-community/Qwen4-35B-A3B-oQ8e-mtp (listed seeders: 0).",
        );
        control.notice(
            "Hugging Face refused access to this model (HTTP 403), so Quip is downloading Qwen4 35B A3B Standard (8-bit) (62.1 GB) from the Pirate Face BitTorrent swarm.\n\
             Trackers, DHT nodes and peers in the swarm can see your IP address and which model you are downloading.\n\
             Quip checks every file against its own pinned SHA-256 before installing it, and stops sharing each torrent as soon as all of its files are verified.\n\
             To turn this fallback off: quip settings set pirate_face_fallback false",
        );
        control.detail("Starting in 5 s. Press Ctrl-C to cancel.".into());
        let mut screen = |width, height| -> Vec<String> {
            modal
                .rows(width, height, Style::default(), Style::default())
                .0
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        let has = |screen: &[String], text: &str| screen.iter().any(|row| row.contains(text));

        // Tall enough for everything, with the blank rows around it.
        let tall = screen(80, 40);
        assert!(has(&tall, "Looking for Qwen4") && has(&tall, "Found 28 of 28"));
        assert!(tall[0].trim().is_empty() && tall.last().unwrap().trim().is_empty());

        for (width, height) in [(80, 12), (80, 14), (60, 16), (100, 11)] {
            let rows = screen(width, height);
            assert!(rows.len() <= usize::from(height), "{height}: {rows:#?}");
            assert!(has(&rows, "Downloading qwen4-standard"), "{rows:#?}");
            assert!(has(&rows, "BitTorrent"), "{rows:#?}");
            assert!(has(&rows, "pirate_face_fallback false"), "{rows:#?}");
            assert!(has(&rows, "  3%"), "{rows:#?}");
            assert!(has(&rows, "Starting in 5 s."), "{rows:#?}");
            assert!(has(&rows, "escape/ctrl+c"), "{rows:#?}");
            // The earlier messages went first.
            assert!(!has(&rows, "Looking for Qwen4"), "{rows:#?}");
        }

        // Too short for the whole notice: it keeps its first line and ends
        // in an ellipsis within the panel's width.
        let rows = screen(80, 9);
        assert!(rows.len() <= 9, "{rows:#?}");
        assert!(has(&rows, "Downloading qwen4-standard"), "{rows:#?}");
        assert!(has(
            &rows,
            "Hugging Face refused access to this model (HTTP 403), so Quip"
        ));
        assert!(!has(&rows, "pirate_face_fallback false"), "{rows:#?}");
        let cut = rows
            .iter()
            .find(|row| row.trim_end().ends_with('…'))
            .unwrap_or_else(|| panic!("no ellipsis in {rows:#?}"));
        assert!(cut.width() < 80, "{cut:?}");
        assert!(has(&rows, "Starting in 5 s.") && has(&rows, "escape/ctrl+c"));
    }

    #[test]
    fn a_pirate_face_notice_shows_above_the_bar_and_the_countdown_can_be_cancelled() {
        let (_, mut modal) = fixture(false);
        modal.draft.model_alias = Some("qwen4-standard".into());
        let (control, progress) = SaveControl::new();
        let (_sender, result) = oneshot::channel();
        modal.result = Some(PendingSave {
            control: control.clone(),
            progress,
            result,
        });
        control.transfer("Downloading", 40, "24.80 GB/62.06 GB".into());
        control.notice("Hugging Face refused access to this model (HTTP 403). Looking for Qwen4 on Pirate Face…");
        control.notice(
            "Hugging Face refused access to this model (HTTP 403), so Quip is downloading Qwen4 (37.3 GB) from the Pirate Face BitTorrent swarm.\nTo turn this fallback off: quip settings set pirate_face_fallback false",
        );
        control.detail("Starting in 5 s. Press Ctrl-C to cancel.".into());
        assert!(modal.progress_changed());
        let screen: Vec<String> = modal
            .rows(80, 40, Style::default(), Style::default())
            .0
            .iter()
            .map(ToString::to_string)
            .collect();
        let position = |text: &str| {
            screen
                .iter()
                .position(|line| line.contains(text))
                .unwrap_or_else(|| panic!("missing {text:?} in {screen:#?}"))
        };
        let title = position("Downloading qwen4-standard");
        let looking = position("Hugging Face refused access");
        let off = position("quip settings set pirate_face_fallback false");
        let bar = position("40%");
        let countdown = position("Starting in 5 s.");
        assert!(title < looking && looking < off && off < bar && bar < countdown);
        // Broken at spaces within the panel's width.
        assert!(
            screen
                .iter()
                .all(|line| line.trim_end().chars().count() <= 80)
        );
        let words: Vec<&str> = screen
            .iter()
            .flat_map(|line| line.split_whitespace())
            .collect();
        for word in ["BitTorrent", "Pirate", "Looking", "pirate_face_fallback"] {
            assert!(words.contains(&word), "{word} in {screen:#?}");
        }

        // Progress keeps the notice and replaces the countdown.
        control.transfer(
            "Downloading from Pirate Face",
            41,
            "Pirate Face: 1 peer, 1 seeder".into(),
        );
        let screen: Vec<String> = modal
            .rows(60, 40, Style::default(), Style::default())
            .0
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(
            screen
                .iter()
                .any(|line| line.contains("pirate_face_fallback false"))
        );
        assert!(screen.iter().any(|line| line.contains("1 peer, 1 seeder")));
        assert!(!screen.iter().any(|line| line.contains("Starting in")));

        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Stay);
        assert!(control.cancellation().is_cancelled());
        control.notice("late");
        control.detail("late".into());
        assert!(
            modal
                .rows(60, 40, Style::default(), Style::default())
                .0
                .iter()
                .all(|line| !line.to_string().contains("late"))
        );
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

    /// A save that wrote only its live part, such as the agent permissions
    /// while a busy daemon defers a model change, keeps the modal open on
    /// its message and the draft, and no longer counts that part as unsaved.
    #[tokio::test]
    async fn a_partial_save_stays_open_and_counts_the_saved_part() {
        struct Partial {
            initial: Draft,
        }
        impl Session for Partial {
            fn validate(&self, _: &Draft) -> Result<(), String> {
                Ok(())
            }
            fn save(self: Arc<Self>, draft: Option<Draft>) -> SaveFuture {
                Box::pin(async move {
                    let draft = draft.expect("a draft with changes");
                    Ok(Applied {
                        message: "Agent permissions and appearance applied. The model change was not applied because the daemon is busy. Retry Save and apply after the current work finishes.".into(),
                        profile: None,
                        retry: Some(Draft {
                            agents: draft.agents,
                            appearance: draft.appearance,
                            ..self.initial.clone()
                        }),
                    })
                })
            }
        }
        let (_, mut modal) = fixture(false);
        modal.session = Arc::new(Partial {
            initial: modal.original.clone(),
        });
        modal.draft.agents.permissions = quip_types::AgentPermissions::RESEARCH;
        modal.draft.appearance.hide_thinking = false;
        modal.draft.model_alias = Some("qwen4-standard".into());
        select(&mut modal, 14);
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

        assert!(!outcome.close);
        assert_eq!(outcome.appearance, Some(modal.draft.appearance));
        assert_eq!(modal.error.as_deref(), Some(outcome.message.as_str()));
        assert_eq!(modal.original.agents, modal.draft.agents);
        assert_eq!(modal.original.appearance, modal.draft.appearance);
        assert_eq!(modal.changed_appearance(), None);
        // Only the model is left to save or discard.
        let options = modal.main_options();
        assert_eq!(options[14], "Save and apply changes");
        assert_eq!(options[15], "Discard changes and close");
        modal.draft.model_alias = modal.original.model_alias.clone();
        assert_eq!(modal.main_options()[15], "Close");
    }

    #[tokio::test]
    async fn outcome_distinguishes_a_saved_draft_from_a_conflict() {
        for fail in [false, true] {
            let (host, mut modal) = fixture(fail);
            modal.draft.codex_skills = false;
            select(&mut modal, 14);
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
