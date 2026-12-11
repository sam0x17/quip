mod agents;

use super::models::grouped;
use crate::{
    editor::Editor,
    settings::{
        Draft, InstanceReport, InstanceRow, MemoryChoices, ModelSummary, SaveControl, SaveStatus,
        Session, Snapshot, Source,
    },
    transcript::safe_text,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_runtime::RuntimePaths;
use quip_types::{DisplayProfile, MemoryMode, TranscriptPreset};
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
const INSTANCE_CHANGE_CHOICES: [&str; 3] = ["Apply and probe", "Apply", "Cancel"];
const IDLE_TITLE: &str = "Idle seconds before unloading (0 keeps models loaded)";
const MEMORY_TITLE: &str = "Model memory";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    Stay,
    Close,
    /// Open the hardware probe's plan, as `/probe` does.
    Probe,
}

/// The main page's rows. A managed engine adds the model memory and
/// hardware probe rows after the instance count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainRow {
    Model,
    Instances,
    Memory,
    Probe,
    Idle,
    Lightpanda,
    Prompt,
    Skills,
    CodexSkills,
    ClaudeSkills,
    Directories,
    Appearance,
    Agents,
    AutoUpdate,
    Save,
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
    instance_report: Option<InstanceReport>,
    memory: Option<MemoryChoices>,
    hardware_probe: Option<String>,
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
    /// Confirm a count that differs from the one measured, or automatic
    /// while it runs another count than the measurement recommends.
    InstanceChange(Box<Draft>),
    Memory,
    /// Confirm a memory mode without a measurement at the draft's count.
    MemoryChange(Box<Draft>),
    Unavailable(&'static str, &'static str),
    /// A read-only explanation the host wrote.
    Note(&'static str, String),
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
            instance_report,
            memory,
            hardware_probe,
            session,
        } = source.open(paths)?;
        Ok(Self {
            path: paths.config.join("settings.toml"),
            original: draft.clone(),
            draft,
            models,
            max_instances,
            instance_report,
            memory,
            hardware_probe,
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
        self.selected = self.main_index(MainRow::Appearance);
        self.show(Mode::Appearance);
    }

    /// The main page's rows in order.
    fn main_rows(&self) -> Vec<MainRow> {
        let managed = self.draft.managed_omlx.is_some();
        [
            MainRow::Model,
            MainRow::Instances,
            MainRow::Memory,
            MainRow::Probe,
            MainRow::Idle,
            MainRow::Lightpanda,
            MainRow::Prompt,
            MainRow::Skills,
            MainRow::CodexSkills,
            MainRow::ClaudeSkills,
            MainRow::Directories,
            MainRow::Appearance,
            MainRow::Agents,
            MainRow::AutoUpdate,
            MainRow::Save,
            MainRow::Close,
        ]
        .into_iter()
        .filter(|row| match row {
            MainRow::Memory => managed && self.memory.is_some(),
            MainRow::Probe => managed && self.hardware_probe.is_some(),
            _ => true,
        })
        .collect()
    }

    fn main_index(&self, row: MainRow) -> usize {
        self.main_rows()
            .iter()
            .position(|candidate| *candidate == row)
            .unwrap_or(0)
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
            Mode::Main => self.main_rows().len(),
            Mode::Agents(page) => page.len(),
            Mode::Model => self.model_choice_count(),
            Mode::Instances => self.instance_options().len(),
            Mode::InstanceChange(_) | Mode::MemoryChange(_) => INSTANCE_CHANGE_CHOICES.len(),
            Mode::Memory => self
                .memory
                .as_ref()
                .map_or(0, |memory| memory.options.len()),
            Mode::Appearance => 9,
            Mode::Unavailable(..) | Mode::Note(..) => 1,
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
            let row = self.main_rows().get(self.selected).copied();
            let toggle = match (&self.mode, row, self.selected) {
                (Mode::Main, Some(MainRow::Lightpanda), _) => self.draft.lightpanda.as_mut(),
                (Mode::Main, Some(MainRow::Skills), _) => Some(&mut self.draft.skills_enabled),
                (Mode::Main, Some(MainRow::CodexSkills), _) => Some(&mut self.draft.codex_skills),
                (Mode::Main, Some(MainRow::ClaudeSkills), _) => Some(&mut self.draft.claude_skills),
                (Mode::Main, Some(MainRow::AutoUpdate), _) => Some(&mut self.draft.auto_update),
                (Mode::Appearance, _, 0) => Some(&mut self.draft.appearance.hide_thinking),
                (Mode::Appearance, _, 1) => Some(&mut self.draft.appearance.expand_tool_output),
                (Mode::Appearance, _, 3) => Some(&mut self.draft.appearance.collapse.reads),
                (Mode::Appearance, _, 4) => Some(&mut self.draft.appearance.collapse.shell),
                (Mode::Appearance, _, 5) => Some(&mut self.draft.appearance.collapse.changes),
                (Mode::Appearance, _, 6) => Some(&mut self.draft.appearance.collapse.other),
                (Mode::Appearance, _, 7) => Some(&mut self.draft.appearance.collapse.mail),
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
            Mode::Main => match self.main_rows()[self.selected] {
                MainRow::Model if self.model_choice_count() == 0 => self.show(Mode::Unavailable(
                    MODEL_TITLE,
                    "No inference model is available.",
                )),
                MainRow::Model => self.show(Mode::Model),
                MainRow::Instances => self.open_instance_picker(),
                MainRow::Memory => self.open_memory_picker(),
                // The probe measures the saved settings, and opening its
                // plan closes this panel, so unsaved changes come first.
                MainRow::Probe if self.draft != self.original => {
                    self.error = Some(
                        "Save or discard the changes first: the probe measures the saved \
                         settings."
                            .into(),
                    );
                }
                MainRow::Probe => return Effect::Probe,
                MainRow::Idle if self.draft.managed_omlx.is_some() => self.edit(Field::IdleTimeout),
                MainRow::Idle => self.show(Mode::Unavailable(
                    IDLE_TITLE,
                    self.unmanaged_hint(
                        "Idle unloading is controlled by the external inference backend.",
                    ),
                )),
                MainRow::Lightpanda => self.show(Mode::Unavailable(
                    "Enable Lightpanda web search and browsing",
                    "Configure the Lightpanda executable in settings.toml.",
                )),
                MainRow::Prompt => self.edit(Field::Prompt),
                MainRow::Directories => self.edit(Field::Directories),
                MainRow::Appearance => self.open_appearance(),
                MainRow::Agents => self.show(Mode::Agents(agents::Page::Permissions)),
                MainRow::Save => self.save(),
                MainRow::Close => return Effect::Close,
                MainRow::Skills
                | MainRow::CodexSkills
                | MainRow::ClaudeSkills
                | MainRow::AutoUpdate => unreachable!("toggled above"),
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
            Mode::Instances => self.select_instances(),
            Mode::InstanceChange(_) => self.confirm_instances(),
            Mode::Memory => self.select_memory(),
            Mode::MemoryChange(_) => self.confirm_memory(),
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
            Mode::Unavailable(..) | Mode::Note(..) => self.show(Mode::Main),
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
            Mode::InstanceChange(_) => Mode::Instances,
            Mode::MemoryChange(_) => Mode::Memory,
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
            Mode::Instances => self.saved_instance_choice(),
            Mode::Memory => self.saved_memory_choice(),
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

    /// The instance picker's choices: with a measurement, automatic and then
    /// each count with what the report says of it; otherwise the counts the
    /// RAM limit allows.
    fn instance_options(&self) -> Vec<String> {
        match &self.instance_report {
            Some(report) if !self.instance_rows().is_empty() => {
                std::iter::once(automatic_label(report))
                    .chain(
                        self.instance_rows()
                            .iter()
                            .map(|row| format!("{}: {}", row.count, row.detail)),
                    )
                    .collect()
            }
            Some(_) => (1..=self.max_instances.unwrap_or_default())
                .map(|count| count.to_string())
                .collect(),
            None => (1..=self.max_instances.unwrap_or_default())
                .map(|count| count.to_string())
                .collect(),
        }
    }

    /// The choice the draft holds.
    fn saved_instance_choice(&self) -> usize {
        let Some(managed) = self.draft.managed_omlx else {
            return 0;
        };
        match &self.instance_report {
            Some(_) if self.instance_rows().is_empty() => (managed.instances.get() as usize - 1)
                .min(self.max_instances.unwrap_or(1).saturating_sub(1) as usize),
            Some(_) if managed.automatic => 0,
            Some(_) => self
                .instance_rows()
                .iter()
                .position(|row| row.count == managed.instances.get())
                .map_or(0, |index| index + 1),
            None => (managed.instances.get() as usize - 1)
                .min(self.max_instances.unwrap_or(1).saturating_sub(1) as usize),
        }
    }

    /// The instance editor's rows for the draft's memory mode: the same
    /// resolved configuration the Model memory row shows.
    fn instance_rows(&self) -> Vec<&InstanceRow> {
        let memory = self
            .draft
            .managed_omlx
            .map_or(MemoryMode::Resident, |managed| managed.memory);
        self.instance_report
            .as_ref()
            .map_or_else(Vec::new, |report| {
                report
                    .rows
                    .iter()
                    .filter(|row| row.memory == memory)
                    .collect()
            })
    }

    fn select_instances(&mut self) {
        let mut candidate = self.draft.clone();
        let managed = candidate.managed_omlx.as_mut().unwrap();
        let rows: Vec<InstanceRow> = self.instance_rows().into_iter().cloned().collect();
        let Some(report) = self.instance_report.as_ref().filter(|_| !rows.is_empty()) else {
            // An unchanged count keeps an automatic count automatic.
            let count = NonZeroU32::new(self.selected as u32 + 1).unwrap();
            if count != managed.instances {
                managed.instances = count;
                managed.automatic = false;
            }
            self.accept_edit(candidate);
            return;
        };
        if self.selected == 0 {
            // Automatic runs the measured count until a probe measures the
            // recommended one, so the switch asks first when they differ.
            let changed = !managed.automatic;
            managed.automatic = true;
            managed.instances = NonZeroU32::new(report.measured).unwrap_or(NonZeroU32::MIN);
            if !changed || report.measured == report.recommended {
                self.accept_edit(candidate);
            } else if let Err(error) = self.session.validate(&candidate) {
                self.error = Some(error);
            } else {
                self.show(Mode::InstanceChange(Box::new(candidate)));
            }
            return;
        }
        let row = &rows[self.selected - 1];
        if !row.available {
            self.error = Some(format!("{} instances: {}.", row.count, row.detail));
            return;
        }
        let measured = if row.memory == report.memory {
            report.measured
        } else {
            self.memory_measured_counts(row.memory)
                .first()
                .copied()
                .unwrap_or_default()
        };
        let count = NonZeroU32::new(row.count).unwrap_or(NonZeroU32::MIN);
        let changed = managed.automatic || managed.instances != count;
        managed.automatic = false;
        managed.instances = count;
        if !changed || row.count == measured {
            self.accept_edit(candidate);
        } else if let Err(error) = self.session.validate(&candidate) {
            self.error = Some(error);
        } else {
            self.show(Mode::InstanceChange(Box::new(candidate)));
        }
    }

    /// Apply and probe, apply, or go back to the counts.
    fn confirm_instances(&mut self) {
        let Mode::InstanceChange(candidate) = &self.mode else {
            return;
        };
        let candidate = (**candidate).clone();
        match self.selected {
            choice @ (0 | 1) => {
                self.draft = candidate;
                self.show(Mode::Main);
                self.start_save(choice == 0);
            }
            _ => self.show(Mode::Instances),
        }
    }

    fn open_memory_picker(&mut self) {
        let Some(memory) = &self.memory else {
            return;
        };
        match &memory.fixed {
            Some(reason) => {
                let reason = reason.clone();
                self.show(Mode::Note(MEMORY_TITLE, reason));
            }
            None => self.show(Mode::Memory),
        }
    }

    /// `Resident: 58.4 GiB, 589,824 tokens measured` and `SSD-backed: …`.
    fn memory_options(&self) -> Vec<String> {
        let Some(memory) = &self.memory else {
            return Vec::new();
        };
        let saved = self.original.managed_omlx.map(|managed| managed.memory);
        memory
            .options
            .iter()
            .map(|option| {
                let name = match option.mode {
                    MemoryMode::SsdPle => "SSD-backed",
                    mode => mode.label(),
                };
                let suffix = if saved == Some(option.mode) {
                    " (saved)"
                } else {
                    ""
                };
                format!("{name}{suffix}: {}", option.detail)
            })
            .collect()
    }

    fn saved_memory_choice(&self) -> usize {
        let mode = self.draft.managed_omlx.map(|managed| managed.memory);
        self.memory
            .as_ref()
            .and_then(|memory| {
                memory
                    .options
                    .iter()
                    .position(|option| Some(option.mode) == mode)
            })
            .unwrap_or(0)
    }

    fn memory_measured_counts(&self, mode: MemoryMode) -> Vec<u32> {
        self.memory
            .as_ref()
            .and_then(|memory| memory.options.iter().find(|option| option.mode == mode))
            .map_or_else(Vec::new, |option| option.measured_counts.clone())
    }

    /// A mode measured at the draft's count applies with the save, its
    /// measured ceiling switched in without a probe; any other mode asks
    /// to apply and probe, or apply at the fallback.
    fn select_memory(&mut self) {
        let Some(option) = self
            .memory
            .as_ref()
            .and_then(|memory| memory.options.get(self.selected))
            .cloned()
        else {
            return;
        };
        let mut candidate = self.draft.clone();
        let Some(managed) = candidate.managed_omlx.as_mut() else {
            return;
        };
        if managed.memory == option.mode {
            self.back();
            return;
        }
        managed.memory = option.mode;
        let measured = if managed.automatic {
            !option.measured_counts.is_empty()
        } else {
            option.measured_counts.contains(&managed.instances.get())
        };
        if measured {
            if managed.automatic
                && let Some(count) = option.measured_counts.first().copied()
            {
                managed.instances = NonZeroU32::new(count).unwrap_or(NonZeroU32::MIN);
            }
            self.accept_edit(candidate);
        } else if let Err(error) = self.session.validate(&candidate) {
            self.error = Some(error);
        } else {
            self.show(Mode::MemoryChange(Box::new(candidate)));
        }
    }

    /// Apply and probe, apply, or go back to the modes.
    fn confirm_memory(&mut self) {
        let Mode::MemoryChange(candidate) = &self.mode else {
            return;
        };
        let candidate = (**candidate).clone();
        match self.selected {
            choice @ (0 | 1) => {
                self.draft = candidate;
                self.show(Mode::Main);
                self.start_save(choice == 0);
            }
            _ => self.show(Mode::Memory),
        }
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
                let instances = match &self.instance_report {
                    Some(report) if managed.automatic => automatic_label(report),
                    Some(report) => format!(
                        "{} (saved; recommended {})",
                        managed.instances, report.recommended
                    ),
                    None => format!("{} (RAM limit {limit})", managed.instances),
                };
                (instances, idle)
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
        let memory = match (&self.memory, self.draft.managed_omlx) {
            (Some(MemoryChoices { fixed: Some(_), .. }), _) => {
                "SSD-backed embeddings (always on with llama.cpp)".to_owned()
            }
            (_, Some(managed)) => managed.memory.label().to_owned(),
            _ => String::new(),
        };
        self.main_rows()
            .into_iter()
            .map(|row| match row {
                MainRow::Model => model_label.clone(),
                MainRow::Instances => format!("Separate model instances: {instances}"),
                MainRow::Memory => format!("Model memory: {memory}"),
                MainRow::Probe => format!(
                    "Hardware probe: {} · Re-run",
                    self.hardware_probe.as_deref().unwrap_or("not measured")
                ),
                MainRow::Idle => format!("Unload after idle: {idle}"),
                MainRow::Lightpanda => self.draft.lightpanda.map_or_else(
                    || "Lightpanda: not configured".into(),
                    |enabled| checkbox("Lightpanda browsing", enabled),
                ),
                MainRow::Prompt => format!("System prompt additions: {prompt}"),
                MainRow::Skills => checkbox("Skill discovery", self.draft.skills_enabled),
                MainRow::CodexSkills => checkbox("Codex skills", self.draft.codex_skills),
                MainRow::ClaudeSkills => checkbox("Claude skills", self.draft.claude_skills),
                MainRow::Directories => format!(
                    "Additional skill directories: {}",
                    self.draft.additional_skill_dirs.len()
                ),
                MainRow::Appearance => "Appearance".into(),
                MainRow::Agents => agents::Page::Permissions.title().into(),
                MainRow::AutoUpdate => checkbox("Automatic Quip updates", self.draft.auto_update),
                MainRow::Save => if dirty {
                    "Save and apply changes"
                } else {
                    "Apply saved settings / reload resources"
                }
                .into(),
                MainRow::Close => if dirty {
                    "Discard changes and close"
                } else {
                    "Close"
                }
                .into(),
            })
            .collect()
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
                Mode::Main
                | Mode::Model
                | Mode::Instances
                | Mode::InstanceChange(_)
                | Mode::Memory
                | Mode::MemoryChange(_)
                | Mode::Appearance
                | Mode::Agents(_) => {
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
                            self.instance_options()
                        }
                        Mode::InstanceChange(candidate) => {
                            push_text(
                                &mut rows,
                                INSTANCE_TITLE,
                                " ",
                                width,
                                accent.add_modifier(Modifier::BOLD),
                            );
                            if let Some(report) = &self.instance_report {
                                rows.push(Line::raw(""));
                                let automatic = candidate
                                    .managed_omlx
                                    .is_some_and(|managed| managed.automatic);
                                push_text(
                                    &mut rows,
                                    &if automatic {
                                        format!(
                                            "Automatic runs {}, the measured count, until a \
                                             probe measures the recommended {} ({}).",
                                            instance_count(report.measured),
                                            report.recommended,
                                            report.probe_duration
                                        )
                                    } else {
                                        format!(
                                            "Changing instances invalidates the capacity \
                                             measurement. Quip uses {} until it is measured \
                                             again ({}).",
                                            grouped(report.fallback_tokens),
                                            report.probe_duration
                                        )
                                    },
                                    " ",
                                    width,
                                    muted,
                                );
                            }
                            INSTANCE_CHANGE_CHOICES
                                .iter()
                                .map(|choice| (*choice).to_owned())
                                .collect()
                        }
                        Mode::Memory => {
                            push_text(
                                &mut rows,
                                MEMORY_TITLE,
                                " ",
                                width,
                                accent.add_modifier(Modifier::BOLD),
                            );
                            self.memory_options()
                        }
                        Mode::MemoryChange(candidate) => {
                            push_text(
                                &mut rows,
                                MEMORY_TITLE,
                                " ",
                                width,
                                accent.add_modifier(Modifier::BOLD),
                            );
                            if let Some(memory) = &self.memory {
                                rows.push(Line::raw(""));
                                let mode = candidate
                                    .managed_omlx
                                    .map_or(MemoryMode::Resident, |managed| managed.memory);
                                push_text(
                                    &mut rows,
                                    &format!(
                                        "{} has no measurement at this instance count. Quip \
                                         uses {} until it is measured ({}).",
                                        mode.label(),
                                        grouped(memory.fallback_tokens),
                                        memory.probe_duration
                                    ),
                                    " ",
                                    width,
                                    muted,
                                );
                            }
                            INSTANCE_CHANGE_CHOICES
                                .iter()
                                .map(|choice| (*choice).to_owned())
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
                Mode::Note(title, explanation) => {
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
        self.start_save(false);
    }

    /// Save and apply the draft; with `probe`, then measure the context of
    /// the daemon that applied it.
    fn start_save(&mut self, probe: bool) {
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
            let saved = if probe {
                session.save_and_probe(draft, control)
            } else {
                session.save_with_progress(draft, control)
            };
            let outcome = match saved.await {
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

/// Automatic with the count it runs now, the measured one, and the count a
/// probe would measure when that differs: `Automatic (2)` or `Automatic (1
/// until a probe; recommended 2)`.
fn automatic_label(report: &InstanceReport) -> String {
    if report.measured == report.recommended {
        format!("Automatic ({})", report.measured)
    } else {
        format!(
            "Automatic ({} until a probe; recommended {})",
            report.measured, report.recommended
        )
    }
}

/// `1 instance` or `2 instances`.
fn instance_count(count: u32) -> String {
    format!("{count} instance{}", if count == 1 { "" } else { "s" })
}

pub(super) fn input_hint(muted: Style) -> Line<'static> {
    hint(INPUT_HINT, muted)
}

pub(super) fn hint(entries: &[(&'static str, &'static str)], muted: Style) -> Line<'static> {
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

pub(super) fn push_text(
    rows: &mut Vec<Line<'static>>,
    text: &str,
    prefix: &str,
    width: u16,
    style: Style,
) {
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

pub(super) const CHECKED: &str = "[✔]";
pub(super) const UNCHECKED: &str = "[ ]";

pub(super) fn checkbox(label: &str, checked: bool) -> String {
    let marker = if checked { CHECKED } else { UNCHECKED };
    format!("{marker}  {label}")
}

pub(super) fn push_choices(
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

/// A modal whose save has finished, closing it, for other tests of the
/// app.
#[cfg(test)]
pub(super) fn saved_modal() -> Modal {
    let mut modal = test_modal();
    let (sender, result) = oneshot::channel();
    let (control, progress) = SaveControl::new();
    let _ = sender.send(Outcome {
        message: "Settings saved.".into(),
        close: true,
        profile: None,
        saved: None,
        appearance: None,
    });
    modal.result = Some(PendingSave {
        result,
        control,
        progress,
    });
    modal
}

/// A managed oMLX modal with its hardware probe row focused.
#[cfg(test)]
pub(super) fn probe_row_modal() -> Modal {
    let (_, mut modal) = tests::memory_modal(&[2], &[2]);
    modal.selected = modal.main_index(MainRow::Probe);
    modal
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Applied, InstanceRow, ManagedOmlxDraft, SaveFuture};
    use std::sync::Mutex;

    /// How long the CLI says a Mac probe takes.
    const MAC_PROBE: &str = "about 8 minutes, usually under 20, at most 45";

    pub(super) struct Host {
        initial: Draft,
        max_instances: Option<u32>,
        instance_report: Option<InstanceReport>,
        memory: Option<MemoryChoices>,
        hardware_probe: Option<String>,
        session: Arc<HostSession>,
    }

    struct HostSession {
        saved: Mutex<Vec<Option<Draft>>>,
        /// Saves that then started a context probe.
        probed: Mutex<Vec<Option<Draft>>>,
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
                instance_report: self.instance_report.clone(),
                memory: self.memory.clone(),
                hardware_probe: self.hardware_probe.clone(),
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

        fn save_and_probe(self: Arc<Self>, draft: Option<Draft>, _: SaveControl) -> SaveFuture {
            Box::pin(async move {
                self.probed.lock().unwrap().push(draft);
                Ok(Applied {
                    message: "Shared settings applied. Measuring the context.".into(),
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
                ..Draft::default()
            },
            max_instances: None,
            instance_report: None,
            memory: None,
            hardware_probe: None,
            session: Arc::new(HostSession {
                saved: Mutex::new(Vec::new()),
                probed: Mutex::new(Vec::new()),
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
            automatic: true,
            idle_timeout_seconds: 900,
            memory: MemoryMode::Resident,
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
    fn the_transcript_preset_sets_thinking_and_every_switch_and_checkboxes_make_it_custom() {
        use quip_types::{Appearance, Collapse};
        let (_, mut modal) = fixture(false);
        select(&mut modal, 9);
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

    /// A modal over a managed Mac profile with automatic instances and a
    /// measurement of one instance that recommends two of three.
    fn measured_modal() -> (Host, Modal) {
        let (mut host, _) = fixture(false);
        host.initial.model_alias = Some("qwen4-abliterated".into());
        host.initial.managed_omlx = Some(ManagedOmlxDraft {
            instances: NonZeroU32::new(2).unwrap(),
            automatic: true,
            idle_timeout_seconds: 900,
            memory: MemoryMode::Resident,
        });
        host.max_instances = Some(3);
        let row = |count, detail: &str, available| InstanceRow {
            count,
            detail: detail.into(),
            available,
            memory: MemoryMode::Resident,
        };
        host.instance_report = Some(InstanceReport {
            recommended: 2,
            measured: 2,
            rows: vec![
                row(1, "1,048,576 predicted", true),
                row(2, "1,048,576 measured", true),
                row(
                    3,
                    "unavailable, 3 resident copies need 175.5 GiB of the 172.8 GiB budget",
                    false,
                ),
            ],
            fallback_tokens: 262_144,
            probe_duration: MAC_PROBE.into(),
            memory: MemoryMode::Resident,
        });
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let modal = Modal::open(&host, &paths, None).unwrap();
        (host, modal)
    }

    fn text(modal: &mut Modal) -> Vec<String> {
        let (rows, _) = modal.rows(200, 40, Style::default(), Style::default());
        rows.into_iter().map(|line| line.to_string()).collect()
    }

    #[test]
    fn the_instance_editor_lists_the_measurement_and_refuses_unavailable_counts() {
        let (host, mut modal) = measured_modal();
        assert_eq!(
            modal.main_options()[1],
            "Separate model instances: Automatic (2)"
        );
        select(&mut modal, 1);
        assert!(matches!(modal.mode, Mode::Instances));
        assert_eq!(modal.selected, 0);
        let text = text(&mut modal);
        let rows: Vec<&str> = text.iter().map(|row| row.trim_end()).collect();
        assert!(rows.contains(&" ▸ Automatic (2)"), "{rows:?}");
        assert!(rows.contains(&"   1   1,048,576 predicted"), "{rows:?}");
        assert!(rows.contains(&"   2   1,048,576 measured"), "{rows:?}");
        assert!(
            rows.iter()
                .any(|row| row.starts_with("   3   unavailable, 3 resident")),
            "{rows:?}"
        );

        // An unavailable count is refused with its reason.
        select(&mut modal, 3);
        assert!(matches!(modal.mode, Mode::Instances));
        assert_eq!(
            modal.error.as_deref(),
            Some(
                "3 instances: unavailable, 3 resident copies need 175.5 GiB of the 172.8 GiB \
                 budget."
            )
        );
        // The measured count applies without a new measurement.
        select(&mut modal, 2);
        assert!(matches!(modal.mode, Mode::Main));
        let managed = modal.draft.managed_omlx.unwrap();
        assert_eq!((managed.instances.get(), managed.automatic), (2, false));
        assert_eq!(
            modal.main_options()[1],
            "Separate model instances: 2 (saved; recommended 2)"
        );
        // Automatic again removes the saved count.
        select(&mut modal, 1);
        assert_eq!(modal.selected, 2);
        select(&mut modal, 0);
        assert!(modal.draft.managed_omlx.unwrap().automatic);
        assert!(modal.draft == host.initial);
        assert!(host.session.saved.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn another_count_asks_to_apply_and_probe_or_apply() {
        for choice in INSTANCE_CHANGE_CHOICES {
            let (host, mut modal) = measured_modal();
            select(&mut modal, 1);
            select(&mut modal, 1);
            assert!(matches!(modal.mode, Mode::InstanceChange(_)));
            // Nothing changes until a choice is made.
            assert!(modal.draft == host.initial);
            let text = text(&mut modal).join("\n");
            assert!(
                text.contains(
                    "Changing instances invalidates the capacity measurement. Quip uses 262,144 \
                     until it is measured again (about 8 minutes, usually under 20, at most \
                     45)."
                ),
                "{text}"
            );
            for option in INSTANCE_CHANGE_CHOICES {
                assert!(text.contains(option), "{text}");
            }
            let index = INSTANCE_CHANGE_CHOICES
                .iter()
                .position(|option| *option == choice)
                .unwrap();
            select(&mut modal, index);
            if choice == "Cancel" {
                assert!(matches!(modal.mode, Mode::Instances));
                assert!(modal.draft == host.initial);
                assert!(!modal.pending());
                continue;
            }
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
            assert!(outcome.close);
            let managed = modal.draft.managed_omlx.unwrap();
            assert_eq!((managed.instances.get(), managed.automatic), (1, false));
            let (saved, probed) = (
                host.session.saved.lock().unwrap().clone(),
                host.session.probed.lock().unwrap().clone(),
            );
            let expected = vec![Some(modal.draft.clone())];
            if choice == "Apply and probe" {
                assert!(saved.is_empty());
                assert!(probed == expected);
                assert!(outcome.message.contains("Measuring the context"));
            } else {
                assert!(saved == expected);
                assert!(probed.is_empty());
            }
        }
    }

    /// After a measurement under the historical pin of one, automatic runs
    /// the measured count, not the recommended one, until a probe measures
    /// that: the label says both, and switching to it from the pin asks to
    /// apply and probe.
    #[tokio::test]
    async fn automatic_shows_the_measured_count_until_a_probe_measures_the_recommended_one() {
        let (mut host, _) = measured_modal();
        let report = host.instance_report.as_mut().unwrap();
        report.measured = 1;
        report.rows[0].detail = "1,048,576 measured".into();
        report.rows[1].detail = "1,048,576 predicted".into();
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();

        // An automatic draft holds the count it runs now.
        host.initial.managed_omlx = Some(ManagedOmlxDraft {
            instances: NonZeroU32::MIN,
            automatic: true,
            idle_timeout_seconds: 900,
            memory: MemoryMode::Resident,
        });
        let modal = Modal::open(&host, &paths, None).unwrap();
        assert_eq!(
            modal.main_options()[1],
            "Separate model instances: Automatic (1 until a probe; recommended 2)"
        );

        // The historical pin of one.
        host.initial.managed_omlx = Some(ManagedOmlxDraft {
            instances: NonZeroU32::MIN,
            automatic: false,
            idle_timeout_seconds: 900,
            memory: MemoryMode::Resident,
        });
        for choice in INSTANCE_CHANGE_CHOICES {
            host.session.saved.lock().unwrap().clear();
            host.session.probed.lock().unwrap().clear();
            let mut modal = Modal::open(&host, &paths, None).unwrap();
            assert_eq!(
                modal.main_options()[1],
                "Separate model instances: 1 (saved; recommended 2)"
            );
            select(&mut modal, 1);
            assert_eq!(
                modal.instance_options()[0],
                "Automatic (1 until a probe; recommended 2)"
            );
            select(&mut modal, 0);
            assert!(matches!(modal.mode, Mode::InstanceChange(_)));
            assert!(modal.draft == host.initial);
            let text = text(&mut modal).join("\n");
            assert!(
                text.contains(
                    "Automatic runs 1 instance, the measured count, until a probe measures the \
                     recommended 2 (about 8 minutes, usually under 20, at most 45)."
                ),
                "{text}"
            );
            let index = INSTANCE_CHANGE_CHOICES
                .iter()
                .position(|option| *option == choice)
                .unwrap();
            select(&mut modal, index);
            if choice == "Cancel" {
                assert!(matches!(modal.mode, Mode::Instances));
                assert!(modal.draft == host.initial);
                continue;
            }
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
            assert!(outcome.close);
            let managed = modal.draft.managed_omlx.unwrap();
            assert_eq!((managed.instances.get(), managed.automatic), (1, true));
            let (saved, probed) = (
                host.session.saved.lock().unwrap().len(),
                host.session.probed.lock().unwrap().len(),
            );
            if choice == "Apply and probe" {
                assert_eq!((saved, probed), (0, 1));
            } else {
                assert_eq!((saved, probed), (1, 0));
            }
        }

        // With the recommended count measured, automatic needs no probe.
        host.instance_report.as_mut().unwrap().measured = 2;
        let mut modal = Modal::open(&host, &paths, None).unwrap();
        select(&mut modal, 1);
        select(&mut modal, 0);
        assert!(matches!(modal.mode, Mode::Main));
        let managed = modal.draft.managed_omlx.unwrap();
        assert_eq!((managed.instances.get(), managed.automatic), (2, true));
    }

    #[test]
    fn without_a_measurement_the_editor_keeps_the_ram_limit_counts() {
        let (mut host, _) = measured_modal();
        host.instance_report = None;
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let mut modal = Modal::open(&host, &paths, None).unwrap();
        assert_eq!(
            modal.main_options()[1],
            "Separate model instances: 2 (RAM limit 3)"
        );
        select(&mut modal, 1);
        assert_eq!(modal.instance_options(), ["1", "2", "3"]);
        assert_eq!(modal.selected, 1);
        // The unchanged count keeps automatic, and another count saves it.
        select(&mut modal, 1);
        assert!(modal.draft == host.initial);
        select(&mut modal, 1);
        select(&mut modal, 2);
        let managed = modal.draft.managed_omlx.unwrap();
        assert_eq!((managed.instances.get(), managed.automatic), (3, false));
        assert!(matches!(modal.mode, Mode::Main));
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
        select(&mut modal, 12);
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
        assert_eq!(options[12], "Save and apply changes");
        assert_eq!(options[13], "Discard changes and close");
        modal.draft.model_alias = modal.original.model_alias.clone();
        assert_eq!(modal.main_options()[13], "Close");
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

    /// A managed oMLX host whose Model memory row annotates both modes;
    /// each mode is measured at the counts given.
    pub(super) fn memory_modal(resident: &[u32], ssd: &[u32]) -> (Host, Modal) {
        let (mut host, _) = measured_modal();
        host.initial.managed_omlx.as_mut().unwrap().automatic = false;
        host.memory = Some(MemoryChoices {
            fixed: None,
            options: vec![
                crate::settings::MemoryOption {
                    mode: MemoryMode::Resident,
                    detail: "58.4 GiB, 589,824 tokens measured".into(),
                    measured_counts: resident.to_vec(),
                },
                crate::settings::MemoryOption {
                    mode: MemoryMode::SsdPle,
                    detail: "36.9 GiB, 1,048,576 measured, ~10% slower".into(),
                    measured_counts: ssd.to_vec(),
                },
            ],
            fallback_tokens: 262_144,
            probe_duration: MAC_PROBE.into(),
        });
        host.hardware_probe = Some("measured 2026-12-09, 589,824 tokens".into());
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let modal = Modal::open(&host, &paths, None).unwrap();
        (host, modal)
    }

    /// The Model memory row lists both modes with what the report says of
    /// each, in the select list every settings page uses; a mode measured
    /// at the saved count applies with the save, its ceiling switched in by
    /// the host without a probe.
    #[tokio::test]
    async fn the_model_memory_row_annotates_each_mode_and_applies_a_measured_one() {
        let (host, mut modal) = memory_modal(&[2], &[2]);
        let main = modal.main_options();
        assert_eq!(
            main[1],
            "Separate model instances: 2 (saved; recommended 2)"
        );
        assert_eq!(main[2], "Model memory: Resident");
        assert_eq!(
            main[3],
            "Hardware probe: measured 2026-12-09, 589,824 tokens · Re-run"
        );
        assert_eq!(main[4], "Unload after idle: 900 seconds");
        select(&mut modal, 2);
        assert!(matches!(modal.mode, Mode::Memory));
        let rows = text(&mut modal);
        let rows: Vec<&str> = rows.iter().map(|row| row.trim_end()).collect();
        assert!(rows.contains(&" Model memory"), "{rows:?}");
        assert!(
            rows.contains(&" ▸ Resident (saved)   58.4 GiB, 589,824 tokens measured"),
            "{rows:?}"
        );
        assert!(
            rows.contains(&"   SSD-backed         36.9 GiB, 1,048,576 measured, ~10% slower"),
            "{rows:?}"
        );
        assert!(
            rows.contains(&" ↑↓ navigate  enter select  escape/ctrl+c cancel"),
            "{rows:?}"
        );
        select(&mut modal, 1);
        assert!(matches!(modal.mode, Mode::Main));
        assert_eq!(
            modal.main_options()[2],
            "Model memory: SSD-backed embeddings"
        );
        assert_eq!(modal.draft.managed_omlx.unwrap().memory, MemoryMode::SsdPle);
        // The instance editor is a view over the same configuration.
        assert_eq!(modal.draft.managed_omlx.unwrap().instances.get(), 2);
        modal.save();
        let outcome = loop {
            if let Some(outcome) = modal.take_outcome() {
                break outcome;
            }
            tokio::task::yield_now().await;
        };
        assert!(outcome.close);
        let saved = host.session.saved.lock().unwrap();
        assert_eq!(
            saved[0].as_ref().unwrap().managed_omlx.unwrap().memory,
            MemoryMode::SsdPle
        );
        assert!(host.session.probed.lock().unwrap().is_empty());
    }

    /// A mode with no measurement at the saved count asks, as the instance
    /// editor does, to apply and probe, apply at the stated fallback, or
    /// cancel.
    #[tokio::test]
    async fn an_unmeasured_memory_mode_asks_to_apply_and_probe() {
        for choice in INSTANCE_CHANGE_CHOICES {
            let (host, mut modal) = memory_modal(&[2], &[]);
            select(&mut modal, 2);
            select(&mut modal, 1);
            assert!(matches!(modal.mode, Mode::MemoryChange(_)));
            assert!(modal.draft == host.initial);
            let shown = text(&mut modal).join("\n");
            assert!(
                shown.contains(
                    "SSD-backed embeddings has no measurement at this instance count. Quip uses \
                     262,144 until it is measured (about 8 minutes, usually under 20, at most \
                     45)."
                ),
                "{shown}"
            );
            for option in INSTANCE_CHANGE_CHOICES {
                assert!(shown.contains(option), "{shown}");
            }
            let index = INSTANCE_CHANGE_CHOICES
                .iter()
                .position(|option| *option == choice)
                .unwrap();
            select(&mut modal, index);
            if choice == "Cancel" {
                assert!(matches!(modal.mode, Mode::Memory));
                assert!(modal.draft == host.initial);
                continue;
            }
            let outcome = loop {
                if let Some(outcome) = modal.take_outcome() {
                    break outcome;
                }
                tokio::task::yield_now().await;
            };
            assert!(outcome.close);
            let (probed, saved) = (
                host.session.probed.lock().unwrap(),
                host.session.saved.lock().unwrap(),
            );
            let sent = if choice == "Apply and probe" {
                assert!(saved.is_empty());
                &probed[0]
            } else {
                assert!(probed.is_empty());
                &saved[0]
            };
            assert_eq!(
                sent.as_ref().unwrap().managed_omlx.unwrap().memory,
                MemoryMode::SsdPle
            );
        }
    }

    /// Managed llama.cpp always maps the embeddings from the GGUF file: the
    /// row is read-only and says why.
    #[test]
    fn the_linux_memory_row_is_read_only() {
        let (mut host, _) = memory_modal(&[], &[]);
        host.initial.managed_omlx.as_mut().unwrap().memory = MemoryMode::SsdPle;
        host.memory = Some(MemoryChoices {
            fixed: Some(
                "SSD-backed embeddings (always on with llama.cpp): llama.cpp maps the \
                 embeddings from the GGUF file."
                    .into(),
            ),
            options: Vec::new(),
            fallback_tokens: 0,
            probe_duration: "about 2 minutes".into(),
        });
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let mut modal = Modal::open(&host, &paths, None).unwrap();
        assert_eq!(
            modal.main_options()[2],
            "Model memory: SSD-backed embeddings (always on with llama.cpp)"
        );
        select(&mut modal, 2);
        assert!(matches!(modal.mode, Mode::Note(..)));
        let shown = text(&mut modal).join("\n");
        assert!(
            shown.contains("llama.cpp maps the embeddings from the GGUF file."),
            "{shown}"
        );
        assert_eq!(modal.key(key(KeyCode::Enter)), Effect::Stay);
        assert!(matches!(modal.mode, Mode::Main));
        assert!(modal.draft == host.initial);
    }

    /// The hardware probe row asks the app for the probe's plan, as `/probe`
    /// opens it; it changes no setting. With unsaved changes it asks for
    /// them to be saved or discarded first, since the probe measures the
    /// saved settings and the plan closes the panel.
    #[test]
    fn the_hardware_probe_row_opens_the_plan_once_nothing_is_unsaved() {
        let mut modal = super::probe_row_modal();
        assert_eq!(modal.key(key(KeyCode::Enter)), Effect::Probe);
        assert!(modal.draft == modal.original);

        modal.draft.system_prompt = "unsaved".into();
        assert_eq!(modal.key(key(KeyCode::Enter)), Effect::Stay);
        assert_eq!(
            modal.error.as_deref(),
            Some("Save or discard the changes first: the probe measures the saved settings.")
        );
        assert_eq!(modal.draft.system_prompt, "unsaved");
    }
}
