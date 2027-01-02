mod agents;
mod context;
mod gpus;
pub(super) mod immediate;
mod info;
mod levels;
mod plans;
mod prompt;
mod remote;
pub(super) use remote::RemoteRead;
mod search;
mod tabs;
use tabs::Tab;
mod theme;
mod thinking;

pub(super) use prompt::PROMPT_READ_LIMIT;

use super::dialog::joined_lines;
use super::models::grouped;
use crate::{
    editor::Editor,
    keymap::{
        Action::{
            TuiInputNewLine, TuiInputSubmit, TuiSelectCancel, TuiSelectConfirm, TuiSelectDown,
            TuiSelectPageDown, TuiSelectPageUp, TuiSelectUp,
        },
        Keymap,
    },
    settings::{
        Draft, FixedRows, InstanceReport, InstanceRow, MemoryChoices, ModelSummary, Overview,
        ProfileFuture, SaveControl, SaveStatus, Session, Snapshot, Source,
    },
    theme::{
        Appearance,
        registry::{Registry, SYSTEM},
    },
    transcript::safe_text,
};
#[cfg(test)]
use crossterm::event::KeyModifiers;
use crossterm::event::{KeyCode, KeyEvent};
use immediate::{Setting, Shown};
use quip_runtime::RuntimePaths;
use quip_types::{ChatModelState, DisplayProfile, MemoryMode, ThinkingLevel, TranscriptPreset};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::{collections::HashSet, num::NonZeroU32, path::PathBuf, sync::Arc};
use tokio::sync::{oneshot, watch};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const MODEL_TITLE: &str = "Default model for chats without a selection";
const INSTANCE_TITLE: &str = "Separate model copies in RAM";
const INSTANCE_CHANGE_CHOICES: [&str; 3] = ["Apply", "Apply and probe", "Cancel"];
const IDLE_TITLE: &str = "Idle seconds before unloading (0 keeps models loaded)";
const MEMORY_TITLE: &str = "Model memory";
const CHECK_PLAN_CHOICES: [&str; 3] = ["Back", "Apply and probe", "Other probe options"];
const PLAN_CHOICES: [&str; 3] = [
    "Keep saved plan",
    "Remove plan and save",
    "Remove plan, save and probe",
];

impl FixedRows {
    fn label(self) -> String {
        format!(
            "{} concurrent requests at {} tokens each",
            self.requests,
            grouped(self.window_tokens)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Effect {
    Stay,
    Download(&'static str),
    Close,
    /// Open the hardware probe's plan, as `/probe` does.
    Probe,
    /// A setting that saves at once took its next value, which the panel
    /// shows; `previous` is the value it showed before.
    Change {
        setting: Setting,
        previous: String,
    },
    /// The thinking level per model pages open, over the chat's models.
    OpenLevels,
    /// A level was chosen for `model`, or `None` to clear its level;
    /// `previous` is the level it replaced.
    Level {
        model: String,
        level: Option<String>,
        previous: Option<String>,
    },
    /// The custom prompt is too long for the inline editor: open it in the
    /// external editor, or read-only without one.
    EditPrompt,
    InspectPrompt,
}

/// The rows of the main page, in order. Code finds a row by what it is,
/// never by its position, so adding a row moves no other row's behavior. A
/// managed engine adds its memory, probe and supported GPU controls
/// after the instance count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainRow {
    Model,
    Instances,
    Memory,
    Probe,
    Gpus,
    IdleUnload,
    OsReserve,
    Backend,
    Lightpanda,
    Prompt,
    InspectPrompt,
    AdvertisedSkills,
    RefreshPrompt,
    SkillDiscovery,
    CodexSkills,
    ClaudeSkills,
    ClaudePluginSkills,
    UserSkills,
    ProjectSkills,
    BuiltinSkills,
    SkillDirectories,
    DisabledSkills,
    Context,
    Thinking,
    ModelThinking,
    ResumeGoals,
    Appearance,
    Interface,
    Agents,
    McpServers,
    Gent,
    Extensions,
    AutoUpdate,
    /// `[retry] enabled`, a checkbox.
    AutoRetry,
    Save,
    Close,
    Nested(search::Section, usize),
}

const SEARCH_LIMIT: usize = 4096;

const MAIN_ROWS: [MainRow; 33] = [
    MainRow::Model,
    MainRow::Instances,
    MainRow::Memory,
    MainRow::Probe,
    MainRow::Gpus,
    MainRow::IdleUnload,
    MainRow::OsReserve,
    MainRow::Backend,
    MainRow::Lightpanda,
    MainRow::Prompt,
    MainRow::SkillDiscovery,
    MainRow::CodexSkills,
    MainRow::ClaudeSkills,
    MainRow::ClaudePluginSkills,
    MainRow::UserSkills,
    MainRow::ProjectSkills,
    MainRow::BuiltinSkills,
    MainRow::SkillDirectories,
    MainRow::DisabledSkills,
    MainRow::Context,
    MainRow::Thinking,
    MainRow::ModelThinking,
    MainRow::ResumeGoals,
    MainRow::Appearance,
    MainRow::Interface,
    MainRow::Agents,
    MainRow::McpServers,
    MainRow::Gent,
    MainRow::Extensions,
    MainRow::AutoUpdate,
    MainRow::AutoRetry,
    MainRow::Save,
    MainRow::Close,
];

/// What the daemon reported, for the read-only rows and the context page.
#[derive(Default)]
struct Live {
    /// The daemon's display profile: the one the terminal had when the
    /// panel opened, then the daemon's answer when one arrives.
    profile: Option<DisplayProfile>,
    /// The daemon's context ceiling, why it has that value and what would
    /// raise it, from the chat's model state.
    ceiling: Option<(u64, String, String)>,
    /// The global default thinking level, from the chat's model state: the
    /// saved `[thinking].default`, else the backend's default.
    thinking_default: Option<ThinkingLevel>,
    /// A checked Mac can serve several requests on one instance.
    pool: Option<quip_types::PoolStatus>,
    refresh: Option<oneshot::Receiver<Option<DisplayProfile>>>,
}

/// One page of choices: a bold title, muted lines under it, the choices,
/// and a muted note after them.
struct ListPage {
    title: String,
    context: Vec<String>,
    options: Vec<String>,
    note: Option<String>,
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
    /// The theme setting chosen in the Theme submenu that this save wrote,
    /// with `None` inside for `system`. The modal sets it, for a partial
    /// save too: the theme then applies at once and ends `--use-theme`.
    pub theme: Option<Option<String>>,
    /// Whether the save sent no draft: the row above Close, named "Apply
    /// saved settings / reload resources" while nothing changed, applied
    /// the saved settings, and the app then reloads as `/reload` does.
    pub reload: bool,
}

/// The terminal's themes, which the Appearance page shows beside the draft and the app fills
/// in when the panel opens.
pub(super) struct Themes {
    /// The read-only keybinding file and issue count beside the theme controls.
    pub(super) keybindings: String,
    /// The themes the Theme submenu offers, `system` first.
    pub(super) names: Vec<String>,
    /// The terminal's appearance, which picks the theme of a `light/dark` pair.
    pub(super) terminal: Appearance,
    /// The theme setting this run applies, `None` for `system`: `--use-theme`, else the saved
    /// theme the terminal started with or last saved from this panel. It differs from the
    /// file's theme while `--use-theme` names another or after a hand edit of the file, and
    /// the terminal keeps showing it until a theme is chosen in the panel.
    pub(super) run_theme: Option<String>,
}

impl Default for Themes {
    fn default() -> Self {
        Self {
            keybindings: "defaults".to_owned(),
            names: Registry::default()
                .names()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            terminal: Appearance::Dark,
            run_theme: None,
        }
    }
}

/// The Appearance page's rows, in order. Code finds a row by what it is,
/// never by its position, as on the main page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AppearanceRow {
    /// Saves at once, as Ctrl+T does.
    ShowThinking,
    ExpandTools,
    /// The transcript preset: compact or full sets the switches below.
    Preset,
    CollapseReads,
    CollapseShell,
    CollapseChanges,
    CollapseOther,
    CollapseMail,
    Theme,
    /// Read-only placeholder until the panel shows the file and its issues.
    Keybindings,
    Back,
}

const APPEARANCE_ROWS: [AppearanceRow; 11] = [
    AppearanceRow::ShowThinking,
    AppearanceRow::ExpandTools,
    AppearanceRow::Preset,
    AppearanceRow::CollapseReads,
    AppearanceRow::CollapseShell,
    AppearanceRow::CollapseChanges,
    AppearanceRow::CollapseOther,
    AppearanceRow::CollapseMail,
    AppearanceRow::Theme,
    AppearanceRow::Keybindings,
    AppearanceRow::Back,
];

impl AppearanceRow {
    fn index(self) -> usize {
        APPEARANCE_ROWS.iter().position(|row| *row == self).unwrap()
    }
}

pub(super) struct Modal {
    pub(super) allocation: bool,
    pub(super) remote_host: Option<String>,
    tab: Tab,
    search: Editor,
    tab_hits: Vec<(usize, std::ops::Range<usize>, Tab)>,
    inspection: tabs::Inspection,
    path: PathBuf,
    session: Arc<dyn Session>,
    read_plans: Option<Arc<crate::settings::ReadPlans>>,
    models: Vec<ModelSummary>,
    pub(super) downloading:
        std::collections::HashMap<&'static str, super::models::install::SettingsDownload>,
    max_instances: Option<u32>,
    instance_report: Option<InstanceReport>,
    memory: Option<MemoryChoices>,
    hardware_probe: Option<String>,
    gpus: Option<gpus::Panel>,
    overview: Overview,
    live: Live,
    original: Draft,
    draft: Draft,
    /// The settings that save at once, outside the draft.
    shown: Shown,
    interface: immediate::Interface,
    /// The chat's models, while the thinking level per model pages are open.
    levels: Option<levels::Models>,
    selected: usize,
    main_selection: Option<MainRow>,
    agents_selection: usize,
    context_selection: usize,
    models_selection: usize,
    hit_rows: Vec<(usize, usize)>,
    pub(super) body_origin: i64,
    mode: Mode,
    error: Option<String>,
    result: Option<PendingSave>,
    themes: Themes,
    /// Whether a theme was chosen in the Theme submenu, even the saved one. Saving then ends
    /// `--use-theme`, as choosing a theme in the upstream submenu does.
    theme_chosen: bool,
    /// Whether this terminal still runs or queues a save of a row that
    /// saves at once. A draft save waits until none is left, so the
    /// session has moved past each of them before it compares the file.
    writes: Option<watch::Receiver<bool>>,
    /// The custom prompt's edit in an external editor.
    external: prompt::External,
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
    /// The proposed replacement lives only on this confirmation page.
    ReplaceRows(Box<Draft>),
    CheckRows,
    Plans(plans::Panel),
    Gpus,
    Unavailable(&'static str, &'static str),
    /// A read-only explanation the host wrote.
    Note(&'static str, String),
    Appearance,
    Interface,
    Theme(Box<theme::Menu>),
    Agents(agents::Page),
    Context,
    Thinking,
    /// The thinking level per model pages: the chat's models, then the
    /// levels of the model at this position.
    Models,
    ModelLevel(usize),
    Info(info::Page),
    Edit(Box<Edit>),
    /// The custom prompt, read-only, when it is too long to edit inline
    /// and no external editor is configured.
    Prompt(Box<prompt::View>),
}

#[derive(Clone, Copy)]
enum Field {
    Prompt,
    Directories,
    DisabledSkills,
    ModelAlias,
    IdleTimeout,
    OsReserve,
    AgentLimit(agents::Limit),
    JobReminder,
    Budget(context::Budget),
    Reasoning(context::ReasoningLimit),
}

struct Edit {
    field: Field,
    initial: String,
    editor: Editor,
}

/// Skill discovery compares exact names, including spaces in quoted
/// frontmatter. Bound allocations before validating the complete draft.
fn disabled_skill_names(value: &str) -> Result<Vec<String>, String> {
    use quip_types::{MAX_DISABLED_SKILL_NAME_BYTES, MAX_DISABLED_SKILLS};

    let mut names = Vec::new();
    for (index, name) in value.lines().enumerate() {
        if name.is_empty() {
            continue;
        }
        if names.len() == MAX_DISABLED_SKILLS {
            return Err(format!(
                "Enter at most {MAX_DISABLED_SKILLS} disabled skill names."
            ));
        }
        if name.len() > MAX_DISABLED_SKILL_NAME_BYTES || name.chars().any(char::is_control) {
            return Err(format!(
                "Line {} needs a name of at most {MAX_DISABLED_SKILL_NAME_BYTES} bytes without control characters.",
                index + 1
            ));
        }
        names.push(name.to_owned());
    }
    Ok(names)
}

impl Field {
    fn title(self) -> String {
        match self {
            Self::Prompt => {
                "System instructions appended to Quip's default prompt (empty restores default)"
            }
            Self::Directories => "Additional skill directories, one absolute path per line",
            Self::DisabledSkills => {
                "Disabled skills, one exact name per line (leave empty to clear)"
            }
            Self::ModelAlias => "Model alias served by the external inference backend",
            Self::IdleTimeout => IDLE_TITLE,
            Self::OsReserve => "Memory for the OS and other apps (0–99%)",
            Self::AgentLimit(limit) => return limit.title(),
            Self::JobReminder => "Background job reminders in minutes (0 turns reminders off)",
            Self::Budget(budget) => budget.title(),
            Self::Reasoning(limit) => limit.title(),
        }
        .into()
    }

    fn single_line(self) -> bool {
        matches!(
            self,
            Self::ModelAlias
                | Self::IdleTimeout
                | Self::OsReserve
                | Self::AgentLimit(_)
                | Self::JobReminder
                | Self::Budget(_)
                | Self::Reasoning(_)
        )
    }
}

impl Modal {
    pub(super) fn input_editor(&self) -> Option<(&Editor, &'static str)> {
        if matches!(self.mode, Mode::Main) && self.result.is_none() {
            return Some((&self.search, "settings-search"));
        }
        if self.filters_models() && self.result.is_none() {
            return Some((&self.levels.as_ref()?.filter, "settings-model-filter"));
        }
        let Mode::Edit(edit) = &self.mode else {
            return None;
        };
        let kind = match edit.field {
            Field::Prompt => "settings-prompt",
            Field::Directories => "settings-directories",
            Field::DisabledSkills => "settings-disabled-skills",
            Field::ModelAlias => "settings-alias",
            Field::IdleTimeout => "settings-timeout",
            Field::OsReserve => "settings-reserve",
            Field::AgentLimit(agents::Limit::Root) => "settings-root",
            Field::AgentLimit(agents::Limit::FanOut) => "settings-fanout",
            Field::AgentLimit(agents::Limit::Depth) => "settings-depth",
            Field::JobReminder => "settings-job-reminder",
            Field::Budget(budget) => budget.title(),
            Field::Reasoning(limit) => limit.title(),
        };
        Some((&edit.editor, kind))
    }

    pub(super) fn open(
        source: &dyn Source,
        paths: &RuntimePaths,
        profile: Option<&DisplayProfile>,
    ) -> Result<Self, String> {
        Self::from_snapshot(source.open(paths)?, paths, profile)
    }

    pub(in crate::app) fn from_snapshot(
        snapshot: Snapshot,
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
            theme_paths: _,
            preferences,
            overview,
        } = snapshot;
        Ok(Self {
            allocation: false,
            remote_host: None,
            path: paths.config.join("settings.toml"),
            shown: Shown::new(&preferences, draft.appearance.hide_thinking),
            interface: Default::default(),
            levels: None,
            gpus: draft.gpus.as_ref().and_then(|choice| {
                session
                    .gpus()
                    .map(|read| gpus::Panel::new(choice.clone(), read))
            }),
            original: draft.clone(),
            draft,
            models,
            downloading: Default::default(),
            max_instances,
            instance_report,
            memory,
            hardware_probe,
            read_plans: if paths.is_remote()
                || overview.backend.mode != crate::settings::BackendMode::ManagedOmlx
            {
                None
            } else {
                Arc::clone(&session).measured_plans()
            },
            session,
            overview,
            live: Live {
                profile: profile.cloned(),
                ..Live::default()
            },
            selected: 0,
            tab: Tab::All,
            search: Editor::new(),
            tab_hits: Vec::new(),
            inspection: tabs::Inspection::default(),
            main_selection: None,
            agents_selection: 0,
            context_selection: 0,
            models_selection: 0,
            hit_rows: Vec::new(),
            body_origin: 0,
            mode: Mode::Main,
            error: None,
            result: None,
            themes: Themes::default(),
            theme_chosen: false,
            writes: None,
            external: prompt::External::default(),
        })
    }

    /// Show the app's themes, terminal appearance and theme setting in use on the Appearance
    /// page.
    pub(super) fn set_themes(&mut self, themes: Themes) {
        self.themes = themes;
    }

    /// Makes a draft save wait for the saves of the rows that save at
    /// once, which `writes` reads `true` for while any is running or
    /// queued.
    pub(super) fn wait_for_writes(&mut self, writes: watch::Receiver<bool>) {
        self.writes = Some(writes);
    }

    /// Follows the daemon: the chat's model state gives the context
    /// ceiling and its reason, and `profile` the daemon's display profile
    /// now, which replaces the one the panel opened with when it arrives.
    pub(super) fn follow_daemon(&mut self, chat: Option<&ChatModelState>, profile: ProfileFuture) {
        self.follow_chat(chat);
        let (sender, receiver) = oneshot::channel();
        self.live.refresh = Some(receiver);
        tokio::spawn(async move {
            let _ = sender.send(profile.await);
        });
    }

    /// What a chat's model state reports: the daemon's context ceiling and
    /// why it has that value, which daemons that predate them send as zero,
    /// and the global default thinking level.
    fn follow_chat(&mut self, chat: Option<&ChatModelState>) {
        self.live.ceiling = chat.filter(|state| state.context_limit > 0).map(|state| {
            (
                state.context_limit,
                state.context_reason.clone(),
                state.context_hint.clone(),
            )
        });
        self.live.thinking_default = chat
            .and_then(|state| state.thinking_default.as_deref())
            .and_then(ThinkingLevel::parse);
    }

    pub(super) fn follow_pool(&mut self, pool: Option<quip_types::PoolStatus>) {
        self.live.pool = pool;
    }

    /// The daemon's display profile has not arrived yet.
    fn refreshing(&self) -> bool {
        self.live.refresh.is_some()
    }

    pub(super) fn open_appearance(&mut self) {
        self.selected = self.main_index(MainRow::Appearance);
        self.show(Mode::Appearance);
    }

    /// Opens the default thinking level list on `level`, for Ctrl+S in
    /// `/thinking`. Enter there chooses it for the draft.
    pub(super) fn open_thinking(&mut self, level: ThinkingLevel) {
        self.selected = self.main_index(MainRow::Thinking);
        self.show(Mode::Thinking);
        if let Some(index) = self
            .thinking_choices()
            .iter()
            .position(|choice| *choice == level)
        {
            self.selected = index;
        }
    }

    /// Opens the Model row on `model`. Enter chooses it for the draft.
    /// The settings save applies it according to the engine's restart policy.
    pub(super) fn open_model(&mut self, model: &str) {
        self.selected = self.main_index(MainRow::Model);
        if self.draft.managed_omlx.is_none() || self.model_choice_count() == 0 {
            return;
        }
        self.show(Mode::Model);
        if let Some(index) = self.models.iter().position(|entry| entry.id == model) {
            self.selected = index;
        }
    }

    /// Keeps the draft's copies of the settings that save at once equal to
    /// what the panel shows, in the saved draft too, so they never count
    /// as unsaved changes: the host saves the draft without them.
    pub(super) fn sync_preferences(&mut self) {
        let hide = self.shown.flag(Setting::HideThinking);
        let automatic = self.shown.flag(Setting::AutoCompact);
        for draft in [&mut self.draft, &mut self.original] {
            draft.appearance.hide_thinking = hide;
            draft.context.auto_compaction = automatic;
        }
    }

    /// Tells the session that `path` was saved at once, outside the draft.
    pub(super) fn note_preference(&self, path: &str) {
        self.session.note_preference(path);
    }

    /// The saved `[thinking].default`, which a model without a level of
    /// its own uses.
    pub(super) fn saved_default_level(&self) -> Option<String> {
        self.original
            .thinking_default
            .map(|level| level.as_str().to_owned())
    }

    /// The setting the selected row saves at once, if it is one.
    fn preference_row(&self) -> Option<Setting> {
        match (&self.mode, self.selected) {
            (Mode::Context, 0) => Some(Setting::AutoCompact),
            (Mode::Context, 1) => Some(Setting::BlockImages),
            (Mode::Appearance, row) if row == AppearanceRow::ShowThinking.index() => {
                Some(Setting::HideThinking)
            }
            (Mode::Interface, row) => self.interface.rows().nth(row),
            _ => None,
        }
    }

    /// The selected row's description, for a row that saves at once.
    fn preference_note(&self) -> Option<String> {
        self.preference_row()
            .map(|setting| setting.description(&self.interface).to_owned())
    }

    pub(super) fn changed_appearance(&self) -> Option<quip_types::Appearance> {
        (self.draft.appearance != self.original.appearance).then(|| self.draft.appearance.clone())
    }

    /// The theme setting the terminal shows while the panel is open: the Theme submenu's
    /// highlight once it has moved, else a theme chosen in this panel and not saved yet. Until
    /// then the terminal keeps the theme this run applies, even when the file names another,
    /// so opening the panel neither undoes `--use-theme` nor applies a hand edit; the Theme
    /// row notes the difference.
    pub(super) fn theme_preview(&self) -> Option<String> {
        if self.remote_host.is_some() {
            return None;
        }
        if let Mode::Theme(menu) = &self.mode
            && let Some(preview) = menu.preview()
        {
            return Some(preview.to_owned());
        }
        self.theme_chosen.then(|| self.theme_setting().to_owned())
    }

    /// The draft's theme setting, `system` without one, as the upstream `getThemeSelection() ||
    /// SYSTEM_THEME_NAME`.
    fn theme_setting(&self) -> &str {
        self.draft
            .appearance
            .theme
            .as_deref()
            .filter(|theme| !theme.is_empty())
            .unwrap_or(SYSTEM)
    }

    /// `Theme: <setting>`, and ` (this run: <name>)` while the terminal applies another
    /// setting: `--use-theme`, or the theme it started with when the file was edited since.
    fn theme_label(&self) -> String {
        let setting = self.theme_setting();
        let mut label = format!("Theme: {}", joined_lines(setting));
        if self.remote_host.is_some() {
            return label;
        }
        let run = self
            .themes
            .run_theme
            .as_deref()
            .filter(|run| !run.is_empty())
            .unwrap_or(SYSTEM);
        if run != setting {
            label.push_str(&format!(" (this run: {})", joined_lines(run)));
        }
        label
    }

    /// Whether a save is in flight. Its outcome closes the panel or shows
    /// why it did not save.
    pub(super) fn pending(&self) -> bool {
        self.result.is_some()
    }

    /// Poll the panel for an outstanding save or inventory read, and for
    /// the daemon's profile while a chat is `attached`. A chat deleted in
    /// another client asks with none attached. Waiting for its profile
    /// could keep the panel over the picker indefinitely.
    pub(super) fn polling(&self, attached: bool) -> bool {
        self.pending()
            || matches!(&self.mode, Mode::Plans(panel) if panel.reading())
            || self.gpus.as_ref().is_some_and(gpus::Panel::reading)
            || attached && (self.refreshing() || self.inspection.pending())
    }

    /// Did the save, inventory read or daemon profile change the panel?
    pub(super) fn progress_changed(&mut self) -> bool {
        let refreshed = self.poll_profile() | self.inspection.poll();
        let inventory = self.poll_gpus() | self.poll_plans();
        let progressed = self.result.as_mut().is_some_and(|save| {
            if save.progress.has_changed().unwrap_or(false) {
                save.progress.borrow_and_update();
                true
            } else {
                false
            }
        });
        refreshed || inventory || progressed
    }

    fn poll_profile(&mut self) -> bool {
        use oneshot::error::TryRecvError;
        let Some(refresh) = self.live.refresh.as_mut() else {
            return false;
        };
        match refresh.try_recv() {
            Err(TryRecvError::Empty) => false,
            Ok(profile) => {
                self.live.refresh = None;
                // No answer keeps the profile the panel opened with.
                let changed = profile.is_some() && profile != self.live.profile;
                if changed {
                    self.refresh_labels(|panel| panel.live.profile = profile);
                }
                changed
            }
            Err(TryRecvError::Closed) => {
                self.live.refresh = None;
                false
            }
        }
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
                theme: None,
                reload: false,
            },
        };
        self.result = None;
        // The saved part is no longer an unsaved change; the rest stays in
        // the draft for a retry.
        let partial = outcome.saved.is_some();
        if let Some(mut saved) = outcome.saved.take() {
            // The rows that save at once keep what the panel shows, which
            // the host never saves from the draft.
            saved.appearance.hide_thinking = self.draft.appearance.hide_thinking;
            saved.context.auto_compaction = self.draft.context.auto_compaction;
            outcome.appearance =
                (saved.appearance != self.original.appearance).then(|| saved.appearance.clone());
            self.refresh_labels(|panel| {
                panel.draft.refresh_unchanged(&panel.original, &saved);
                panel.original = saved;
                panel.sync_preferences();
            });
        }
        // A theme chosen in the submenu applies once a save wrote it: the
        // whole draft, or a partial save whose saved part holds it. The Theme
        // row then names no other theme for this run.
        let wrote_theme = outcome.close
            || (partial && self.original.appearance.theme == self.draft.appearance.theme);
        if self.theme_chosen && wrote_theme {
            self.theme_chosen = false;
            self.themes.run_theme = self.draft.appearance.theme.clone();
            outcome.theme = Some(self.draft.appearance.theme.clone());
        }
        if !outcome.close {
            self.error = Some(outcome.message.clone());
        }
        Some(outcome)
    }

    fn choice_at(&self, row: u16) -> Option<usize> {
        if self.result.is_some() || matches!(self.mode, Mode::Edit(_) | Mode::Prompt(_)) {
            return None;
        }
        let relative = usize::try_from(i64::from(row) - self.body_origin).ok()?;
        self.hit_rows
            .iter()
            .find(|(y, _)| *y == relative)
            .map(|&(_, index)| index)
    }

    pub(super) fn click(&mut self, row: u16) -> Effect {
        let Some(index) = self.choice_at(row) else {
            return Effect::Stay;
        };
        if let Mode::Theme(menu) = &mut self.mode {
            let outcome = menu.click(index);
            self.theme_outcome(outcome);
            return Effect::Stay;
        }
        self.error = None;
        self.selected = index;
        self.activate(true, false)
    }

    /// The wheel invokes movement directly, even with the arrow keys unbound.
    pub(super) fn wheel(&mut self, down: bool) -> Effect {
        if self.result.is_some() {
            return Effect::Stay;
        }
        self.error = None;
        match &mut self.mode {
            Mode::Theme(menu) => menu.wheel(down),
            Mode::Edit(edit) => {
                let width = edit.editor.layout_width();
                if down {
                    edit.editor.navigate_down(width);
                } else {
                    edit.editor.navigate_up(width);
                }
            }
            Mode::Prompt(view) => view.step(down),
            _ => self.move_selection(down),
        }
        Effect::Stay
    }

    fn move_selection(&mut self, down: bool) {
        self.move_by(down, 1)
    }

    fn move_by(&mut self, down: bool, count: usize) {
        let size = match self.mode {
            Mode::Main => self.main_rows().len(),
            Mode::Agents(page) => page.len(),
            Mode::Model => self.model_choice_count(),
            Mode::Instances => self.instance_options().len(),
            Mode::ReplaceRows(_) => self.plan_choices().len(),
            Mode::CheckRows => CHECK_PLAN_CHOICES.len(),
            Mode::Plans(ref panel) => panel.page().options.len(),
            Mode::InstanceChange(_) | Mode::MemoryChange(_) => self.change_choices().len(),
            Mode::Gpus => self.gpu_panel().len(),
            Mode::Memory => self
                .memory
                .as_ref()
                .map_or(0, |memory| memory.options.len()),
            Mode::Appearance => APPEARANCE_ROWS.len(),
            Mode::Interface => self.interface.rows().count() + 1,
            Mode::Context => context::ROWS,
            Mode::Thinking => self.thinking_choices().len() + 1,
            Mode::Models => self.levels.as_ref().map_or(1, levels::Models::rows),
            Mode::ModelLevel(model) => self.level_rows(model),
            Mode::Info(page) => self.info_entries(page).len() + 1,
            Mode::Unavailable(..) | Mode::Note(..) => 1,
            Mode::Theme(_) | Mode::Edit(_) | Mode::Prompt(_) => unreachable!(),
        };
        self.selected = if count == 1 && matches!(self.mode, Mode::Main | Mode::Models) && size > 0
        {
            if down {
                (self.selected + 1) % size
            } else {
                (self.selected + size - 1) % size
            }
        } else {
            if down {
                self.selected
                    .saturating_add(count)
                    .min(size.saturating_sub(1))
            } else {
                self.selected.saturating_sub(count)
            }
        };
    }

    #[cfg(test)]
    pub(super) fn key(&mut self, key: KeyEvent) -> Effect {
        self.key_with(key, &Keymap::defaults(crate::keymap::Platform::default()))
    }

    pub(super) fn key_with(&mut self, key: KeyEvent, keymap: &Keymap) -> Effect {
        let action = keymap.first_match(crate::keymap::order::SELECT, &key);
        let cancel = action == Some(TuiSelectCancel);
        if let Some(save) = &self.result {
            if cancel {
                save.control.cancel();
            }
            return Effect::Stay;
        }
        self.error = None;
        if let Mode::Theme(menu) = &mut self.mode {
            let outcome = menu.key_with(key, keymap);
            self.theme_outcome(outcome);
            return Effect::Stay;
        }
        if cancel {
            if self.allocation || matches!(self.mode, Mode::Main) {
                return Effect::Close;
            }
            self.back();
            return Effect::Stay;
        }
        if action.is_none()
            && keymap.matches(crate::keymap::Action::AppModelsDownload, &key)
            && let Some(model) = self.download_choice()
        {
            return if key.kind == crossterm::event::KeyEventKind::Press {
                Effect::Download(model)
            } else {
                Effect::Stay
            };
        }
        if action.is_none()
            && keymap.matches(crate::keymap::Action::AppModelsDflash, &key)
            && let Some(model) = self.managed_choice().map(|model| model.id)
            && let Some(enabled) = self.draft.dflash.get_mut(model)
        {
            if key.kind == crossterm::event::KeyEventKind::Press {
                *enabled = !*enabled;
            }
            return Effect::Stay;
        }
        if self.allocation
            && action.is_none()
            && keymap.matches(crate::keymap::Action::AppModelsSave, &key)
        {
            return self.apply_allocation();
        }
        if let Mode::Edit(edit) = &mut self.mode {
            if super::input::dialog_key(&mut edit.editor, key, keymap, edit.field.single_line()) {
                self.finish_edit();
            }
            return Effect::Stay;
        }
        if matches!(self.mode, Mode::Main)
            && action.is_none()
            && let Some(tab) = self.tab.pressed(keymap, &key)
        {
            return self.switch_tab(tab);
        }
        if let Some(direction @ (TuiSelectUp | TuiSelectDown)) = action {
            return self.wheel(direction == TuiSelectDown);
        }
        if matches!(self.mode, Mode::Prompt(_)) {
            self.prompt_key(key, action);
            return Effect::Stay;
        }
        if let Some(page @ (TuiSelectPageUp | TuiSelectPageDown)) = action {
            // Searchable lists have a fixed page size, including before
            // the first render. Page keys stop at either end even when Up and Down wrap.
            let rows = if matches!(self.mode, Mode::Main | Mode::Models) {
                levels::PAGE
            } else {
                self.hit_rows.len().max(1)
            };
            self.move_by(page == TuiSelectPageDown, rows);
            return Effect::Stay;
        }
        let space = key.code == KeyCode::Char(' ') && key.modifiers.is_empty();
        let choose = action == Some(TuiSelectConfirm)
            || (key.code == KeyCode::Char('\n')
                && key.modifiers.is_empty()
                && !keymap.configured(TuiSelectConfirm))
            || (space && matches!(self.mode, Mode::Main) && self.search.is_empty());
        if !choose {
            if matches!(self.mode, Mode::Main) {
                let action = keymap.first_match(crate::keymap::order::INPUT, &key);
                let previous = self.search.text().to_owned();
                super::input::edit_bounded(&mut self.search, key, action, SEARCH_LIMIT);
                if self.search.text() != previous {
                    self.changed_search();
                }
                return Effect::Stay;
            }
            if matches!(self.mode, Mode::Gpus) && action.is_none() && self.adjust_gpu(key) {
                return Effect::Stay;
            }
            if matches!(self.mode, Mode::Models) && self.models_key(key, keymap) {
                return Effect::Stay;
            }
            if let KeyCode::Char(ch @ ('j' | 'k')) = key.code
                && key.modifiers.is_empty()
            {
                self.move_selection(ch == 'j');
                return Effect::Stay;
            }
        }
        self.activate(choose, space)
    }

    fn activate(&mut self, choose: bool, space: bool) -> Effect {
        let main_row = if matches!(self.mode, Mode::Main) {
            let Some(row) = self.main_rows().get(self.selected).copied() else {
                return Effect::Stay;
            };
            Some(row)
        } else {
            None
        };
        // Keep focus on a checkbox after changing it, including on repeated Space.
        if choose || space {
            if matches!(self.mode, Mode::Gpus) && self.toggle_gpu() {
                return Effect::Stay;
            }
            if matches!(self.mode, Mode::Agents(agents::Page::Permissions)) && self.agent_toggle() {
                return Effect::Stay;
            }
            if let Some(setting) = self.preference_row() {
                let previous = self.shown.cycle(setting);
                self.sync_preferences();
                return Effect::Change { setting, previous };
            }
            let toggle = match (&self.mode, self.selected) {
                (Mode::Main, _) => match main_row.expect("main row checked above") {
                    MainRow::Lightpanda => self.draft.lightpanda.as_mut(),
                    MainRow::Gent => Some(&mut self.draft.gent_enabled),
                    MainRow::SkillDiscovery => Some(&mut self.draft.skills_enabled),
                    MainRow::CodexSkills => Some(&mut self.draft.codex_skills),
                    MainRow::ClaudeSkills => Some(&mut self.draft.claude_skills),
                    MainRow::ClaudePluginSkills => Some(&mut self.draft.claude_plugin_skills),
                    MainRow::BuiltinSkills => Some(&mut self.draft.builtin_skills),
                    MainRow::UserSkills => Some(&mut self.draft.user_skills),
                    MainRow::ProjectSkills => Some(&mut self.draft.project_skills),
                    MainRow::ResumeGoals => Some(&mut self.draft.goals.resume_after_restart),
                    MainRow::AutoUpdate => Some(&mut self.draft.auto_update),
                    MainRow::AutoRetry => Some(&mut self.draft.auto_retry),
                    _ => None,
                },
                (Mode::Context, context::LOOP_GUARD) => Some(&mut self.draft.reasoning.loop_guard),
                (Mode::Info(info::Page::Extensions), row) => {
                    self.draft.extensions.values_mut().nth(row)
                }
                (Mode::Appearance, row) => {
                    let collapse = &mut self.draft.appearance.collapse;
                    match APPEARANCE_ROWS[row] {
                        AppearanceRow::ExpandTools => {
                            Some(&mut self.draft.appearance.expand_tool_output)
                        }
                        AppearanceRow::CollapseReads => Some(&mut collapse.reads),
                        AppearanceRow::CollapseShell => Some(&mut collapse.shell),
                        AppearanceRow::CollapseChanges => Some(&mut collapse.changes),
                        AppearanceRow::CollapseOther => Some(&mut collapse.other),
                        AppearanceRow::CollapseMail => Some(&mut collapse.mail),
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(value) = toggle {
                *value = !*value;
                // The Save and Close labels can change when the draft becomes
                // dirty, which can also change the order of fuzzy matches.
                if let Some(row) = main_row
                    && !self.search.is_empty()
                {
                    self.selected = self.main_index(row);
                    self.hit_rows.clear();
                }
                return Effect::Stay;
            }
        }
        if !choose {
            return Effect::Stay;
        }

        match self.mode {
            Mode::Main => match main_row.expect("main row checked above") {
                MainRow::Model if self.model_choice_count() == 0 => self.show(Mode::Unavailable(
                    MODEL_TITLE,
                    "No inference model is available.",
                )),
                MainRow::Model => self.show(Mode::Model),
                MainRow::Instances | MainRow::Memory | MainRow::Gpus
                    if self.remote_capacity_changed() =>
                {
                    self.error =
                        Some("Save and reopen /settings to refresh capacity on the host.".into());
                }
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
                MainRow::Probe if self.draft.fixed_rows.is_some() => self.show(Mode::CheckRows),
                MainRow::Probe => return Effect::Probe,
                MainRow::Gpus => self.open_gpus(),
                MainRow::OsReserve => self.edit(Field::OsReserve),
                MainRow::IdleUnload if self.draft.managed_omlx.is_some() => {
                    self.edit(Field::IdleTimeout)
                }
                MainRow::IdleUnload => self.show(Mode::Unavailable(
                    IDLE_TITLE,
                    self.unmanaged_hint(
                        "Idle unloading is controlled by the external inference backend.",
                    ),
                )),
                MainRow::Backend => self.show(Mode::Info(info::Page::Backend)),
                MainRow::Lightpanda => self.show(Mode::Unavailable(
                    "Enable Lightpanda web search and browsing",
                    "Configure the Lightpanda executable in settings.toml.",
                )),
                MainRow::InspectPrompt => return self.open_inspection(false),
                MainRow::AdvertisedSkills => return self.open_inspection(true),
                MainRow::RefreshPrompt => return Effect::InspectPrompt,
                MainRow::Prompt if self.long_prompt() => return Effect::EditPrompt,
                MainRow::Prompt => self.edit(Field::Prompt),
                MainRow::SkillDirectories => self.edit(Field::Directories),
                MainRow::DisabledSkills => self.edit(Field::DisabledSkills),
                MainRow::Nested(section, index) => {
                    // Opening a search hit lets the user inspect its description
                    // before taking a second action to change the value.
                    self.show(section.mode());
                    self.selected = index;
                }
                MainRow::Context => self.show(Mode::Context),
                MainRow::Thinking => self.show(Mode::Thinking),
                MainRow::ModelThinking => return Effect::OpenLevels,
                MainRow::Appearance => self.open_appearance(),
                MainRow::Interface => self.show(Mode::Interface),
                MainRow::Agents => self.show(Mode::Agents(agents::Page::Permissions)),
                MainRow::McpServers => self.show(Mode::Info(info::Page::McpServers)),
                MainRow::Extensions => self.show(Mode::Info(info::Page::Extensions)),
                MainRow::Save => self.save(),
                MainRow::Close => return Effect::Close,
                // Checkboxes change above.
                MainRow::Gent
                | MainRow::SkillDiscovery
                | MainRow::CodexSkills
                | MainRow::ClaudeSkills
                | MainRow::ClaudePluginSkills
                | MainRow::BuiltinSkills
                | MainRow::UserSkills
                | MainRow::ProjectSkills
                | MainRow::ResumeGoals
                | MainRow::AutoUpdate
                | MainRow::AutoRetry => unreachable!(),
            },
            // Only verified files can become the new default. Always let
            // the draft return to the original model.
            Mode::Model
                if self.draft.managed_omlx.is_some()
                    && !self.models[self.selected].installed
                    && self.original.model_alias.as_deref()
                        != Some(self.models[self.selected].id) =>
            {
                self.error = Some(format!(
                    "{} needs a download before you can select it.",
                    self.models[self.selected].name
                ));
            }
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
                self.error = Some(match self.session.model_setup_command(model) {
                    Some(command) => format!(
                        "Run `{}` in a terminal to set up the managed engine.",
                        safe_text(&command)
                    ),
                    None => "This host does not offer managed model setup.".into(),
                });
            }
            Mode::Instances => self.select_instances(),
            Mode::Plans(_) => self.select_plan(),
            Mode::InstanceChange(_) => self.confirm_instances(),
            Mode::ReplaceRows(_) => self.confirm_replacement(),
            Mode::CheckRows => match self.selected {
                1 => {
                    self.back();
                    self.start_save(true);
                }
                2 => return Effect::Probe,
                _ => self.back(),
            },
            Mode::Memory => self.select_memory(),
            Mode::MemoryChange(_) => self.confirm_memory(),
            Mode::Gpus if self.allocation => return self.apply_allocation(),
            Mode::Gpus => self.leave_gpus(),
            Mode::Appearance => match APPEARANCE_ROWS[self.selected] {
                // The preset row goes from compact to full and back; custom
                // switches go to compact. The switches change in the draft,
                // and whether thinking shows saves at once, as Show thinking
                // does.
                AppearanceRow::Preset => {
                    let mut appearance = self.draft.appearance.clone();
                    appearance.apply(match appearance.preset() {
                        Some(TranscriptPreset::Compact) => TranscriptPreset::Full,
                        Some(TranscriptPreset::Full) | None => TranscriptPreset::Compact,
                    });
                    self.draft.appearance.collapse = appearance.collapse;
                    if appearance.hide_thinking != self.shown.flag(Setting::HideThinking) {
                        let previous = self.shown.cycle(Setting::HideThinking);
                        self.sync_preferences();
                        return Effect::Change {
                            setting: Setting::HideThinking,
                            previous,
                        };
                    }
                }
                AppearanceRow::Theme => {
                    let menu = theme::Menu::open(
                        self.theme_setting(),
                        self.themes.names.clone(),
                        self.themes.terminal,
                    );
                    self.show(Mode::Theme(Box::new(menu)));
                }
                AppearanceRow::Keybindings => {}
                AppearanceRow::Back => self.show(Mode::Main),
                // Show thinking saves at once and the checkboxes change
                // above.
                AppearanceRow::ShowThinking
                | AppearanceRow::ExpandTools
                | AppearanceRow::CollapseReads
                | AppearanceRow::CollapseShell
                | AppearanceRow::CollapseChanges
                | AppearanceRow::CollapseOther
                | AppearanceRow::CollapseMail => unreachable!(),
            },
            Mode::Interface => self.show(Mode::Main),
            Mode::Agents(page) => self.select_agent_option(page),
            Mode::Context => self.select_context_option(),
            Mode::Thinking => self.select_thinking_default(),
            Mode::Models => self.select_model(),
            Mode::ModelLevel(model) => return self.select_level(model),
            Mode::Info(_) | Mode::Unavailable(..) | Mode::Note(..) => self.show(Mode::Main),
            Mode::Theme(_) | Mode::Edit(_) | Mode::Prompt(_) => unreachable!(),
        }
        Effect::Stay
    }

    /// Act on what the Theme submenu returned. A chosen theme goes into the draft, `system`
    /// as no setting, and the page returns to its Theme row, as the upstream `SettingsList` does.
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
        let paste = |filter: &mut Editor| {
            !text.is_empty()
                && filter.text().len().saturating_add(text.len()) <= SEARCH_LIMIT
                && filter.insert(&text.replace(char::is_control, " ")).is_ok()
        };
        if self.result.is_none() && matches!(self.mode, Mode::Main) && paste(&mut self.search) {
            self.changed_search();
        } else if self.result.is_none()
            && self.filters_models()
            && let Some(models) = &mut self.levels
            && paste(&mut models.filter)
        {
            self.changed_model_filter();
        }
        if let Mode::Edit(edit) = &mut self.mode {
            // The editor strips terminal escapes and other controls. Dropping
            // those bytes in an exact name could disable a different skill.
            if matches!(edit.field, Field::DisabledSkills)
                && text
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
            {
                self.error = Some("Skill names cannot contain control characters.".into());
                return;
            }
            if edit.field.single_line() && text.contains(['\r', '\n']) {
                self.error = Some(match edit.field {
                    Field::IdleTimeout
                    | Field::OsReserve
                    | Field::AgentLimit(_)
                    | Field::JobReminder
                    | Field::Budget(_)
                    | Field::Reasoning(_) => "Enter a number on one line.".into(),
                    _ => "Enter a single model alias.".into(),
                });
            } else if let Err(error) = edit.editor.insert(text) {
                self.error = Some(match edit.field {
                    Field::Prompt => prompt::past_the_editor(),
                    _ => error.to_string(),
                });
            } else {
                self.error = None;
            }
        }
    }

    fn back(&mut self) {
        if let Mode::Plans(panel) = &mut self.mode
            && panel.go_back()
        {
            self.selected = 0;
            self.hit_rows.clear();
            return;
        }
        let parent = match &self.mode {
            Mode::Agents(agents::Page::Files | agents::Page::Workspace) => {
                Mode::Agents(agents::Page::Permissions)
            }
            Mode::Edit(edit) if matches!(edit.field, Field::AgentLimit(_) | Field::JobReminder) => {
                Mode::Agents(agents::Page::Permissions)
            }
            Mode::Theme(_) => Mode::Appearance,
            Mode::ReplaceRows(candidate)
                if self.memory.is_some()
                    && candidate
                        .managed_omlx
                        .is_some_and(|m| m.memory == MemoryMode::SsdPle) =>
            {
                Mode::Memory
            }
            Mode::ReplaceRows(_) | Mode::InstanceChange(_) | Mode::Plans(_) => Mode::Instances,
            Mode::MemoryChange(_) => Mode::Memory,
            Mode::Gpus => return self.leave_gpus(),
            Mode::Edit(edit) if matches!(edit.field, Field::Budget(_) | Field::Reasoning(_)) => {
                Mode::Context
            }
            Mode::ModelLevel(_) => Mode::Models,
            _ => Mode::Main,
        };
        self.show(parent);
    }

    fn show(&mut self, mode: Mode) {
        match self.mode {
            Mode::Main => {
                self.main_selection = self.main_rows().get(self.selected).copied();
                self.agents_selection = 0;
                self.context_selection = 0;
                self.models_selection = 0;
            }
            Mode::Agents(agents::Page::Permissions) => self.agents_selection = self.selected,
            Mode::Context => self.context_selection = self.selected,
            Mode::Models => self.models_selection = self.selected,
            _ => {}
        }
        self.selected = match mode {
            // Leaving the Theme submenu returns to its row, as the reference
            // agent's `SettingsList` does.
            Mode::Appearance if matches!(self.mode, Mode::Theme(_)) => AppearanceRow::Theme.index(),
            Mode::Main => self.main_selection.map_or(0, |row| self.main_index(row)),
            Mode::Agents(page) => page.selected(self.draft.agents, self.agents_selection),
            Mode::Context => self.context_selection,
            Mode::Thinking => self.current_thinking_choice(),
            Mode::Models => self.models_selection,
            Mode::ModelLevel(model) => self.current_level_choice(model),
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
            (true, _) if self.overview.backend.mode == crate::settings::BackendMode::ManagedLlamaCpp => Mode::Note(
                INSTANCE_TITLE,
                "Quip chooses the number of model copies automatically as chats request them. Available memory and the selected context window limit how many fit.".into(),
            ),
            // Automatic needs no manual RAM limit.
            (true, _) if self.draft.fixed_rows.is_some() => Mode::Instances,
            (true, None) => Mode::Unavailable(
                INSTANCE_TITLE,
                "Could not determine the RAM limit for separate model instances.",
            ),
            (true, Some(0)) => Mode::Unavailable(
                INSTANCE_TITLE,
                "Managed oMLX needs at least 96 GiB RAM total and 64 GiB after the macOS reserve.",
            ),
            (true, Some(_)) => Mode::Instances,
        };
        self.show(mode);
    }

    /// Keep Automatic available even before the first measurement.
    fn instance_options(&self) -> Vec<String> {
        let mut options = Vec::new();
        if let Some(plan) = self.draft.fixed_rows {
            options.push(format!("Keep saved plan ({})", plan.label()));
        }
        let rows = self.instance_rows();
        if let Some(report) = self.instance_report.as_ref().filter(|_| !rows.is_empty()) {
            options.push(automatic_label(report));
            options.extend(
                rows.iter()
                    .map(|row| format!("{}: {}", row.count, row.detail)),
            );
        } else {
            options.push("Automatic".into());
            options.extend((1..=self.max_instances.unwrap_or_default()).map(|n| n.to_string()));
        }
        if self.read_plans.is_some() {
            options.push("Review measured capacity plans…".into());
        }
        options
    }

    /// The choice the draft holds.
    fn saved_instance_choice(&self) -> usize {
        if self.draft.fixed_rows.is_some() {
            return 0;
        }
        let Some(managed) = self.draft.managed_omlx else {
            return 0;
        };
        if managed.automatic {
            return 0;
        }
        let rows = self.instance_rows();
        if rows.is_empty() {
            return managed.instances.get().min(self.max_instances.unwrap_or(0)) as usize;
        }
        rows.iter()
            .position(|row| row.count == managed.instances.get())
            .map_or(0, |index| index + 1)
    }

    /// The instance editor's rows for the draft's memory mode: the same
    /// resolved configuration the Model memory row shows.
    fn instance_rows(&self) -> Vec<&InstanceRow> {
        let memory = self
            .draft
            .managed_omlx
            .filter(|_| self.memory.is_some())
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
        if let Some(read) = self.read_plans.clone()
            && self.selected + 1 == self.instance_options().len()
        {
            return self.open_plans(read);
        }
        if self.draft.fixed_rows.is_some() {
            return self.select_replacement();
        }
        let mut candidate = self.draft.clone();
        let managed = candidate.managed_omlx.as_mut().unwrap();
        let rows: Vec<InstanceRow> = self.instance_rows().into_iter().cloned().collect();
        let Some(report) = self.instance_report.as_ref().filter(|_| !rows.is_empty()) else {
            managed.automatic = self.selected == 0;
            if let Some(count) = NonZeroU32::new(self.selected as u32) {
                managed.instances = count;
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

    /// Keep, Automatic, then the same counts as the ordinary picker.
    fn select_replacement(&mut self) {
        if self.selected == 0 {
            self.back();
            return;
        }
        let mut candidate = self.draft.clone();
        let managed = candidate.managed_omlx.as_mut().unwrap();
        managed.automatic = self.selected == 1;
        if !managed.automatic {
            let count = match self.instance_rows().get(self.selected - 2) {
                Some(row) if !row.available => {
                    self.error = Some(format!("{} instances: {}.", row.count, row.detail));
                    return;
                }
                Some(row) => row.count,
                None => self.selected as u32 - 1,
            };
            managed.instances = NonZeroU32::new(count).unwrap_or(NonZeroU32::MIN);
        }
        self.offer_replacement(candidate);
    }

    fn offer_replacement(&mut self, mut candidate: Draft) {
        candidate.fixed_rows.as_mut().unwrap().remove = true;
        if let Err(error) = self.session.validate(&candidate) {
            self.error = Some(error);
        } else {
            self.show(Mode::ReplaceRows(Box::new(candidate)));
        }
    }

    fn plan_choices(&self) -> &'static [&'static str] {
        if self.remote_host.is_some() {
            &PLAN_CHOICES[..2]
        } else {
            &PLAN_CHOICES
        }
    }

    fn change_choices(&self) -> &'static [&'static str] {
        if self.remote_host.is_some() {
            &["Apply", "Cancel"]
        } else {
            &INSTANCE_CHANGE_CHOICES
        }
    }

    fn confirm_replacement(&mut self) {
        let Mode::ReplaceRows(candidate) = &self.mode else {
            return;
        };
        if self.selected == 0 {
            self.back();
            return;
        }
        // A failed save must never queue a plan removal for a later edit.
        let candidate = (**candidate).clone();
        let probe = self.selected == 2;
        self.show(Mode::Main);
        self.submit_save(Some(candidate), probe);
    }

    /// Apply, apply and probe, or go back to the counts.
    fn confirm_instances(&mut self) {
        let Mode::InstanceChange(candidate) = &self.mode else {
            return;
        };
        let candidate = (**candidate).clone();
        match self.selected {
            choice @ (0 | 1) if choice == 0 || self.remote_host.is_none() => {
                self.draft = candidate;
                self.show(Mode::Main);
                self.start_save(choice == 1);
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
        if candidate.fixed_rows.is_some() {
            managed.automatic = true;
            return self.offer_replacement(candidate);
        }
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

    /// Apply, apply and probe, or go back to the modes.
    fn confirm_memory(&mut self) {
        let Mode::MemoryChange(candidate) = &self.mode else {
            return;
        };
        let candidate = (**candidate).clone();
        match self.selected {
            choice @ (0 | 1) if choice == 0 || self.remote_host.is_none() => {
                self.draft = candidate;
                self.show(Mode::Main);
                self.start_save(choice == 1);
            }
            _ => self.show(Mode::Memory),
        }
    }

    fn edit(&mut self, field: Field) {
        let value = match field {
            Field::Prompt => self.draft.system_prompt.clone(),
            Field::DisabledSkills => self.draft.disabled_skills.join("\n"),
            Field::Directories => self
                .draft
                .additional_skill_dirs
                .iter()
                .map(|path| path.to_string_lossy())
                .collect::<Vec<_>>()
                .join("\n"),
            Field::ModelAlias => self.model_alias().unwrap_or_default().to_owned(),
            Field::IdleTimeout | Field::OsReserve | Field::AgentLimit(_) | Field::JobReminder => {
                String::new()
            }
            Field::Budget(budget) => budget
                .get(&self.draft.context)
                .map_or_else(String::new, |tokens| tokens.to_string()),
            Field::Reasoning(limit) => limit.value(self.draft.reasoning),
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
            self.back();
            return;
        }
        let mut candidate = self.draft.clone();
        match edit.field {
            Field::Prompt => candidate.system_prompt = value.to_owned(),
            Field::DisabledSkills => match disabled_skill_names(value) {
                Ok(names) => candidate.disabled_skills = names,
                Err(error) => {
                    self.error = Some(error);
                    return;
                }
            },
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
            Field::Budget(budget) => {
                if let Err(error) = budget.set(&mut candidate.context, value) {
                    self.error = Some(error.into());
                    return;
                }
            }
            Field::Reasoning(limit) => {
                if let Err(error) = limit.set(&mut candidate.reasoning, value) {
                    self.error = Some(error.into());
                    return;
                }
            }
            Field::JobReminder => {
                let value = value.trim();
                let Some(minutes) = value
                    .parse::<u16>()
                    .ok()
                    .filter(|_| value.bytes().all(|byte| byte.is_ascii_digit()))
                else {
                    self.error = Some("Enter whole minutes from 0 to 65535.".into());
                    return;
                };
                candidate.agents.job_reminder_minutes = minutes;
            }
            Field::OsReserve => {
                let value = value.trim();
                let value = value.strip_suffix('%').unwrap_or(value);
                let Some(percent) = value.parse::<u8>().ok().filter(|percent| {
                    *percent < 100 && value.bytes().all(|byte| byte.is_ascii_digit())
                }) else {
                    self.error = Some("Enter a whole percentage from 0 to 99.".into());
                    return;
                };
                candidate.managed_omlx.as_mut().unwrap().os_reserve_percent = percent;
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

    fn accept_edit(&mut self, mut candidate: Draft) {
        if let Err(error) = self.session.validate(&candidate) {
            self.error = Some(error);
            return;
        }
        if self.overview.backend.mode == crate::settings::BackendMode::ManagedLlamaCpp
            && let (Some(old), Some(new)) = (self.draft.managed_omlx, candidate.managed_omlx)
            && old.os_reserve_percent != new.os_reserve_percent
            && let Some(choice) = &candidate.gpus
            && let Some(read) = self.session.gpus_for_draft(&candidate)
        {
            self.gpus = Some(gpus::Panel::new(choice.clone(), read));
            self.hardware_probe = Some("checking GPUs…".into());
        }
        let changed_model = self.draft.model_alias != candidate.model_alias;
        if let (Some(old), Some(mac)) = (self.draft.managed_omlx, candidate.managed_omlx)
            && self.overview.backend.mode == crate::settings::BackendMode::ManagedOmlx
            && (changed_model
                || old.os_reserve_percent != mac.os_reserve_percent
                || (!old.automatic && mac.automatic && self.instance_report.is_none()))
            && let Some(capacity) = self.session.mac_capacity(&candidate)
        {
            self.max_instances = Some(capacity.maximum);
            self.instance_report = capacity.report;
            self.memory = capacity.memory;
            self.hardware_probe = capacity.hardware_probe;
            if mac.automatic && candidate.fixed_rows.is_none() {
                candidate.managed_omlx.as_mut().unwrap().instances = capacity.automatic;
            }
        } else if changed_model && candidate.managed_omlx.is_some() && self.remote_host.is_none() {
            self.memory = self.session.model_memory(&candidate);
            self.instance_report = None;
        }
        self.draft = candidate;
        self.back();
    }

    // Remote estimates belong to the model and reserve the host read.
    // A fresh snapshot after saving supplies the new limits.
    fn remote_capacity_changed(&self) -> bool {
        self.remote_host.is_some()
            && self.draft.managed_omlx.is_some()
            && (self.draft.model_alias != self.original.model_alias
                || self.draft.managed_omlx.map(|m| m.os_reserve_percent)
                    != self.original.managed_omlx.map(|m| m.os_reserve_percent))
    }

    fn running_model(&self) -> Option<&str> {
        self.live
            .profile
            .as_ref()
            .map(|profile| profile.model.as_str())
    }

    fn model_alias(&self) -> Option<&str> {
        self.draft
            .model_alias
            .as_deref()
            .or_else(|| self.running_model())
    }

    fn unmanaged_hint(&self, external: &'static str) -> &'static str {
        if self.model_alias().is_some() {
            external
        } else {
            "Choose a model on the Model row for setup instructions."
        }
    }

    fn edit_external_alias(&self) -> bool {
        self.draft.managed_omlx.is_none() && self.draft.model_alias.is_some()
    }

    fn model_choice_count(&self) -> usize {
        self.models.len() + usize::from(self.edit_external_alias())
    }

    fn managed_choice(&self) -> Option<&ModelSummary> {
        if !matches!(self.mode, Mode::Model) || self.draft.managed_omlx.is_none() {
            return None;
        }
        self.models.get(self.selected)
    }

    fn download_choice(&self) -> Option<&'static str> {
        self.managed_choice().filter(|m| !m.installed).map(|m| m.id)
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
                } else if !entry.installed {
                    " · Not downloaded"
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

    fn main_label(&self, row: MainRow) -> String {
        let dirty = self.original != self.draft;
        let model = self.model_alias().unwrap_or("none");
        let unmanaged = if self.model_alias().is_some() {
            "external backend"
        } else {
            "requires a managed engine"
        };
        match row {
            MainRow::Nested(..) => unreachable!("submenu results carry their own label"),
            MainRow::InspectPrompt => self.inspection.label(false),
            MainRow::AdvertisedSkills => self.inspection.label(true),
            MainRow::RefreshPrompt => "Refresh prompt and skill counts".into(),
            MainRow::Model if self.draft.managed_omlx.is_some() => {
                let name = self
                    .models
                    .iter()
                    .find(|entry| entry.id == model)
                    .map_or(model, |entry| entry.name);
                format!("Model: {name}")
            }
            MainRow::Model if self.model_alias().is_some() => {
                let active = self
                    .running_model()
                    .filter(|running| *running != model)
                    .map_or_else(String::new, |running| format!(" (running: {running})"));
                format!("External model: {model}{active}")
            }
            MainRow::Model => "Model: none".into(),
            MainRow::Instances | MainRow::Memory | MainRow::Gpus
                if self.remote_capacity_changed() =>
            {
                let name = match row {
                    MainRow::Instances => "Model copies",
                    MainRow::Memory => MEMORY_TITLE,
                    _ => "GPU memory limits",
                };
                format!("{name} · save and reopen to refresh")
            }
            MainRow::Instances
                if self.overview.backend.mode == crate::settings::BackendMode::ManagedLlamaCpp =>
            {
                "Separate model instances: Automatic".into()
            }
            MainRow::Instances => match self.draft.managed_omlx {
                Some(managed) => {
                    if let Some(plan) = self.draft.fixed_rows {
                        return format!("Saved plan: {} on one copy", plan.label());
                    }
                    let limit = self
                        .max_instances
                        .map_or_else(|| "unknown".into(), |count| count.to_string());
                    let instances = match &self.instance_report {
                        Some(report) if managed.automatic => automatic_label(report),
                        Some(report) => format!(
                            "{} (saved; recommended {})",
                            managed.instances, report.recommended
                        ),
                        None if managed.automatic => {
                            format!("Automatic (up to {}, RAM limit {limit})", managed.instances)
                        }
                        None => format!("{} (RAM limit {limit})", managed.instances),
                    };
                    if self.read_plans.is_some() {
                        format!("Capacity plan and model copies: {instances}")
                    } else {
                        format!("Separate model instances: {instances}")
                    }
                }
                None => format!("Separate model instances: {unmanaged}"),
            },
            MainRow::Memory => {
                let memory = match (&self.memory, self.draft.managed_omlx) {
                    (Some(MemoryChoices { fixed: Some(_), .. }), _) => {
                        "SSD-backed embeddings (always on with llama.cpp)".to_owned()
                    }
                    (_, Some(managed)) => managed.memory.label().to_owned(),
                    _ => String::new(),
                };
                format!("Model memory: {memory}")
            }
            MainRow::Gpus => self.gpu_label(),
            MainRow::Probe => {
                let measurement = self.hardware_probe.as_deref().unwrap_or("not measured");
                if self.draft.fixed_rows.is_some() {
                    format!("Check saved plan · ordinary capacity {measurement}")
                } else {
                    format!("Hardware probe: {measurement} · Re-run")
                }
            }
            MainRow::OsReserve => {
                let percent = self
                    .draft
                    .managed_omlx
                    .expect("managed memory reserve")
                    .os_reserve_percent;
                let kind = if self.overview.backend.mode
                    == crate::settings::BackendMode::ManagedLlamaCpp
                {
                    "each GPU’s VRAM"
                } else {
                    "unified memory"
                };
                format!("Memory for the OS and other apps: {percent}% of {kind}")
            }
            MainRow::IdleUnload => match self.draft.managed_omlx {
                Some(managed) if managed.idle_timeout_seconds == 0 => {
                    "Unload after idle: never".into()
                }
                Some(managed) => {
                    format!(
                        "Unload after idle: {} seconds",
                        managed.idle_timeout_seconds
                    )
                }
                None => format!("Unload after idle: {unmanaged}"),
            },
            MainRow::Backend => info::Page::Backend.row(self),
            MainRow::Lightpanda => self.draft.lightpanda.map_or_else(
                || "Lightpanda: not configured".into(),
                |enabled| checkbox("Lightpanda browsing", enabled),
            ),
            MainRow::Prompt => {
                let prompt = &self.draft.system_prompt;
                if prompt.is_empty() {
                    "System prompt additions: none".into()
                } else {
                    format!(
                        "System prompt additions: {} characters",
                        prompt.chars().count()
                    )
                }
            }
            MainRow::SkillDiscovery => checkbox("Skill discovery", self.draft.skills_enabled),
            MainRow::CodexSkills => checkbox("Codex skills", self.draft.codex_skills),
            MainRow::ClaudeSkills => checkbox("Claude skills", self.draft.claude_skills),
            MainRow::ClaudePluginSkills => checkbox(
                if self.draft.claude_skills {
                    "Claude plugin skills"
                } else {
                    "Claude plugin skills (requires Claude skills)"
                },
                self.draft.claude_plugin_skills,
            ),
            MainRow::BuiltinSkills => checkbox("Built-in skills", self.draft.builtin_skills),
            MainRow::DisabledSkills => {
                format!("Disabled skills: {}", self.draft.disabled_skills.len())
            }
            MainRow::UserSkills => checkbox("User skills", self.draft.user_skills),
            MainRow::ProjectSkills => checkbox("Project skills", self.draft.project_skills),
            MainRow::SkillDirectories => format!(
                "Additional skill directories: {}",
                self.draft.additional_skill_dirs.len()
            ),
            MainRow::Context => context::row(&self.draft.context),
            MainRow::Thinking => {
                thinking::row(self.draft.thinking_default, self.backend_thinking())
            }
            MainRow::ModelThinking => format!(
                "Thinking per model: {}",
                immediate::levels_summary(&self.shown.levels)
            ),
            MainRow::ResumeGoals => checkbox(
                "Resume goals after restart",
                self.draft.goals.resume_after_restart,
            ),
            MainRow::Appearance => "Appearance".into(),
            MainRow::Interface => "Terminal interface".into(),
            MainRow::Agents => agents::Page::Permissions.title().into(),
            MainRow::Gent => checkbox("Gent MCP", self.draft.gent_enabled),
            MainRow::McpServers => info::Page::McpServers.row(self),
            MainRow::Extensions => info::Page::Extensions.row(self),
            MainRow::AutoUpdate => checkbox("Automatic Quip updates", self.draft.auto_update),
            MainRow::AutoRetry => checkbox("Automatic model retry", self.draft.auto_retry),
            MainRow::Save if dirty => "Save and apply changes".into(),
            MainRow::Save if self.remote_host.is_some() => "Apply saved host settings".into(),
            MainRow::Save => "Apply saved settings / reload resources".into(),
            MainRow::Close if dirty => "Discard changes and close".into(),
            MainRow::Close => "Close".into(),
        }
    }

    /// The page of choices the current mode shows.
    fn list_page(&self) -> Option<ListPage> {
        self.list_for(&self.mode)
    }

    fn list_for(&self, mode: &Mode) -> Option<ListPage> {
        let page = |title: &str, options| ListPage {
            title: title.into(),
            context: Vec::new(),
            options,
            note: None,
        };
        Some(match mode {
            Mode::Main => self.main_page(),
            Mode::Model => page(
                if self.draft.managed_omlx.is_some() {
                    MODEL_TITLE
                } else if self.model_alias().is_some() {
                    "External model and managed engine setup"
                } else {
                    "Managed engine setup"
                },
                self.model_options(),
            ),
            Mode::Instances if self.draft.fixed_rows.is_some() => ListPage {
                title: "Saved plan or separate model copies".into(),
                context: vec![
                    "Quip checks the plan at engine launch. Run quip doctor to check for fallback."
                        .into(),
                ],
                options: self.instance_options(),
                note: None,
            },
            Mode::Instances if self.read_plans.is_some() => page(
                "Capacity plan or separate model copies",
                self.instance_options(),
            ),
            Mode::Instances => page(INSTANCE_TITLE, self.instance_options()),
            Mode::Plans(panel) => panel.page(),
            Mode::CheckRows => ListPage {
                title: "Check the saved plan?".into(),
                context: vec![
                    self.draft.fixed_rows?.label(),
                    "Quip applies the saved settings and waits for current turns to finish. \
                     The probe temporarily stops the engine and checks this plan on one copy."
                        .into(),
                ],
                options: CHECK_PLAN_CHOICES
                    .iter()
                    .map(|choice| (*choice).into())
                    .collect(),
                note: None,
            },
            Mode::ReplaceRows(candidate) => {
                let plan = candidate.fixed_rows?.label();
                let managed = candidate.managed_omlx?;
                let replacement = if self.memory.is_some() && managed.memory == MemoryMode::SsdPle {
                    "Automatic with SSD-backed embeddings".to_owned()
                } else if managed.automatic {
                    "Automatic".to_owned()
                } else {
                    instance_count(managed.instances.get())
                };
                ListPage {
                    title: "Remove the saved plan?".into(),
                    context: vec![
                        format!("Replace {plan} with {replacement}."),
                        "Saving removes [capacity.plan] and applies your other edits. Without a \
                         matching measurement, Quip uses the fallback context."
                            .into(),
                    ],
                    options: self
                        .plan_choices()
                        .iter()
                        .map(|choice| (*choice).into())
                        .collect(),
                    note: None,
                }
            }
            Mode::InstanceChange(candidate) => ListPage {
                title: INSTANCE_TITLE.into(),
                context: self
                    .instance_report
                    .as_ref()
                    .map(|report| {
                        let automatic = candidate
                            .managed_omlx
                            .is_some_and(|managed| managed.automatic);
                        if automatic {
                            format!(
                                "Automatic runs {}, the measured count, until a probe \
                                 measures the recommended {} ({}).",
                                instance_count(report.measured),
                                report.recommended,
                                report.probe_duration
                            )
                        } else {
                            format!(
                                "Changing instances invalidates the capacity measurement. \
                                 Quip uses {} until it is measured again ({}).",
                                grouped(report.fallback_tokens),
                                report.probe_duration
                            )
                        }
                    })
                    .into_iter()
                    .collect(),
                options: self
                    .change_choices()
                    .iter()
                    .map(|choice| (*choice).into())
                    .collect(),
                note: None,
            },
            Mode::Gpus => {
                let reserve = self
                    .draft
                    .managed_omlx
                    .map_or(0, |managed| managed.os_reserve_percent);
                let mut page = self.gpu_panel().page(self.allocation, reserve);
                if self.allocation
                    && let Some(model) = &self.draft.model_alias
                {
                    page.context.insert(
                        0,
                        format!("Limits apply to all chats. Capacity preview for {model}."),
                    );
                }
                page
            }
            Mode::Memory => page(MEMORY_TITLE, self.memory_options()),
            Mode::MemoryChange(candidate) => ListPage {
                title: MEMORY_TITLE.into(),
                context: self
                    .memory
                    .as_ref()
                    .map(|memory| {
                        let mode = candidate
                            .managed_omlx
                            .map_or(MemoryMode::Resident, |managed| managed.memory);
                        format!(
                            "{} has no measurement at this instance count. Quip uses {} \
                             until it is measured ({}).",
                            mode.label(),
                            grouped(memory.fallback_tokens),
                            memory.probe_duration
                        )
                    })
                    .into_iter()
                    .collect(),
                options: self
                    .change_choices()
                    .iter()
                    .map(|choice| (*choice).into())
                    .collect(),
                note: None,
            },
            Mode::Agents(agent_page) => {
                let sequences = match self.live.pool {
                    Some(pool) if pool.waiting_for_idle => Some(1),
                    // The live status carries the reduced count under
                    // pressure. A healthy pool omits its nominal count.
                    Some(pool) => pool.max_requests.and_then(|n| u32::try_from(n).ok()),
                    // Independent Linux copies vary by demand. The draft
                    // alone cannot tell us how many are currently serving.
                    None if self.draft.gpus.is_some() => None,
                    None => Some(self.draft.managed_omlx.map_or_else(
                        || {
                            self.draft
                                .external_inference_slots
                                .map_or(1, std::num::NonZeroU32::get)
                        },
                        |plan| {
                            plan.instances
                                .get()
                                .min(self.max_instances.unwrap_or(u32::MAX))
                        },
                    )),
                };
                page(
                    agent_page.title(),
                    agent_page.options(self.draft.agents, sequences),
                )
            }
            Mode::Appearance => {
                let appearance = &self.draft.appearance;
                let collapse = appearance.collapse;
                let preset = match appearance.preset() {
                    Some(TranscriptPreset::Compact) => "compact",
                    Some(TranscriptPreset::Full) => "full",
                    None => "custom",
                };
                let options = APPEARANCE_ROWS
                    .iter()
                    .map(|row| match row {
                        AppearanceRow::ShowThinking => checkbox(
                            Setting::HideThinking.label(),
                            !self.shown.flag(Setting::HideThinking),
                        ),
                        AppearanceRow::ExpandTools => {
                            checkbox("Expand tool output", appearance.expand_tool_output)
                        }
                        AppearanceRow::Preset => format!("Transcript: {preset}"),
                        AppearanceRow::CollapseReads => {
                            checkbox("Collapse reads and searches", collapse.reads)
                        }
                        AppearanceRow::CollapseShell => {
                            checkbox("Collapse shell commands", collapse.shell)
                        }
                        AppearanceRow::CollapseChanges => {
                            checkbox("Collapse edits and writes", collapse.changes)
                        }
                        AppearanceRow::CollapseOther => {
                            checkbox("Collapse other tools", collapse.other)
                        }
                        AppearanceRow::CollapseMail => {
                            checkbox("Collapse agent mail", collapse.mail)
                        }
                        AppearanceRow::Theme => self.theme_label(),
                        AppearanceRow::Keybindings => {
                            format!("Keybindings: {}", joined_lines(&self.themes.keybindings))
                        }
                        AppearanceRow::Back => "Back to settings".into(),
                    })
                    .collect();
                let mut page = page("Appearance", options);
                page.note = self.preference_note();
                page
            }
            Mode::Interface => {
                let mut options: Vec<String> = self
                    .interface
                    .rows()
                    .map(|setting| {
                        format!(
                            "{}: {}",
                            setting.label(),
                            setting.display(self.shown.value(setting))
                        )
                    })
                    .collect();
                options.push("Back to settings".into());
                ListPage {
                    title: "Terminal interface".into(),
                    context: vec![if self.remote_host.is_some() {
                        "Each change saves the remote host's default at once.".into()
                    } else {
                        "Each change applies and saves at once.".into()
                    }],
                    options,
                    note: self.preference_note(),
                }
            }
            Mode::Context => self.context_page(),
            Mode::Thinking => self.thinking_page(),
            Mode::Models => self.models_page(),
            Mode::ModelLevel(model) => self.level_page(*model),
            Mode::Info(info_page) => self.info_page(*info_page),
            Mode::Theme(_)
            | Mode::Unavailable(..)
            | Mode::Note(..)
            | Mode::Edit(_)
            | Mode::Prompt(_) => return None,
        })
    }

    #[cfg(test)]
    pub(super) fn rows(
        &mut self,
        width: u16,
        height: u16,
        accent: Style,
        muted: Style,
    ) -> (Vec<Line<'static>>, Option<(u16, u16)>) {
        self.rows_with(
            width,
            height,
            accent,
            muted,
            &Keymap::defaults(Default::default()),
        )
    }

    pub(super) fn rows_with(
        &mut self,
        width: u16,
        height: u16,
        accent: Style,
        muted: Style,
        keys: &Keymap,
    ) -> (Vec<Line<'static>>, Option<(u16, u16)>) {
        let cancel = keys.text(TuiSelectCancel);
        let confirm = keys.text(TuiSelectConfirm);
        let short_cancel = keys.compact_cancel("esc");
        let navigation = keys.navigation();
        let toggle = if confirm.is_empty() {
            "space".to_owned()
        } else {
            format!("space/{confirm}")
        };
        self.hit_rows.clear();
        self.tab_hits.clear();
        let heading = self.remote_host.as_ref().map_or_else(
            || Line::raw(""),
            |host| {
                let label = super::dialog::truncate(&format!(" Remote · {host}"), width.into());
                Line::styled(label, accent)
            },
        );
        let mut rows = vec![heading];
        let mut cursor = None;
        if let Some(save) = &self.result {
            let model = self.draft.model_alias.as_deref().unwrap_or_default();
            let progress = save.progress.borrow();
            let (mut progress, _) = progress_rows(
                &progress,
                model,
                (width, height),
                (accent, muted),
                cancel,
                self.error.as_deref(),
            );
            if self.remote_host.is_some() && progress.first().is_some_and(|line| line.width() == 0)
            {
                progress[0] = rows.remove(0);
            }
            return (progress, None);
        } else {
            match &self.mode {
                Mode::Main
                | Mode::Model
                | Mode::Instances
                | Mode::InstanceChange(_)
                | Mode::ReplaceRows(_)
                | Mode::CheckRows
                | Mode::Plans(_)
                | Mode::Memory
                | Mode::MemoryChange(_)
                | Mode::Gpus
                | Mode::Appearance
                | Mode::Interface
                | Mode::Agents(_)
                | Mode::Context
                | Mode::Thinking
                | Mode::Models
                | Mode::ModelLevel(_)
                | Mode::Info(_) => {
                    let ListPage {
                        title,
                        context,
                        options,
                        note,
                    } = self.list_page().expect("a list mode has a page");
                    if self.allocation {
                        rows.push(super::models::allocation::header(width, true, keys).0);
                    } else {
                        push_text(
                            &mut rows,
                            &title,
                            " ",
                            width,
                            accent.add_modifier(Modifier::BOLD),
                        );
                    }
                    if matches!(self.mode, Mode::Main) {
                        self.tab_hits = self.tab.render(&mut rows, width, accent, muted, keys);
                    }
                    for line in &context {
                        push_text(&mut rows, line, " ", width, muted);
                    }
                    if matches!(self.mode, Mode::Main) {
                        self.selected = self.selected.min(options.len().saturating_sub(1));
                        let query = self
                            .search
                            .display_with_cursor_column(width.saturating_sub(3).max(1), 1);
                        cursor = Some((
                            query
                                .cursor
                                .0
                                .saturating_add(2)
                                .min(width.saturating_sub(1)),
                            rows.len() as u16,
                        ));
                        rows.push(Line::from(vec![
                            Span::styled("> ", accent),
                            Span::raw(query.lines.into_iter().next().unwrap_or_default()),
                        ]));
                    }
                    rows.push(Line::raw(""));
                    let selection_is_checkbox = options.get(self.selected).is_some_and(|option| {
                        [CHECKED, UNCHECKED]
                            .iter()
                            .any(|marker| option.starts_with(marker))
                    });
                    let escape = if matches!(self.mode, Mode::Main) {
                        "cancel"
                    } else {
                        "back"
                    };
                    let footer = if self.allocation {
                        hint(
                            &[
                                (&navigation, "move"),
                                ("space", "toggle"),
                                (keys.text(crate::keymap::Action::AppModelsSave), "save"),
                                (short_cancel, "discard"),
                            ],
                            muted,
                        )
                    } else if matches!(self.mode, Mode::Main) {
                        let activate = if self.search.is_empty() {
                            toggle.as_str()
                        } else {
                            confirm
                        };
                        hint(
                            &[
                                ("type", "to search"),
                                (&navigation, "move"),
                                (
                                    activate,
                                    if selection_is_checkbox {
                                        "toggle"
                                    } else {
                                        "select"
                                    },
                                ),
                                (short_cancel, escape),
                            ],
                            muted,
                        )
                    } else if self.download_choice().is_some() {
                        hint(
                            &[
                                (&navigation, "move"),
                                (
                                    keys.text(crate::keymap::Action::AppModelsDownload),
                                    "to download",
                                ),
                                (short_cancel, escape),
                            ],
                            muted,
                        )
                    } else if selection_is_checkbox {
                        hint(
                            &[
                                (&navigation, "move"),
                                (&toggle, "toggle"),
                                (short_cancel, escape),
                            ],
                            muted,
                        )
                    } else if self.preference_row().is_some() {
                        hint(
                            &[
                                (&navigation, "move"),
                                (&toggle, "change"),
                                (short_cancel, escape),
                            ],
                            muted,
                        )
                    } else if self.filters_models() {
                        hint(
                            &[
                                ("type", "filter"),
                                (&navigation, "move"),
                                (confirm, "select"),
                                (short_cancel, escape),
                            ],
                            muted,
                        )
                    } else {
                        hint(
                            &[
                                (&navigation, "navigate"),
                                (confirm, "select"),
                                (cancel, "cancel"),
                            ],
                            muted,
                        )
                    };
                    let mut note_rows = Vec::new();
                    if let Some(model) = self.managed_choice()
                        && let Some(enabled) = self.draft.dflash.get(model.id)
                    {
                        let mut label = format!("DFlash-2 {}", if *enabled { "on" } else { "off" });
                        let shortcut = keys.text(crate::keymap::Action::AppModelsDflash);
                        if !shortcut.is_empty() {
                            label.push_str(&format!(" · {shortcut} to toggle"));
                        }
                        push_text(&mut note_rows, &label, " ", width, muted);
                    }
                    if let Some(note) = note {
                        note_rows.push(Line::raw(""));
                        push_text(&mut note_rows, &note, " ", width, muted);
                    }
                    // Reserve space for the position, controls, bottom padding,
                    // any note and any error.
                    let available = usize::from(height)
                        .saturating_sub(
                            rows.len()
                                + 4
                                + note_rows.len()
                                + error_height(self.error.as_deref(), width, muted),
                        )
                        .max(1);
                    if options.is_empty() {
                        push_text(&mut rows, "No matching settings", "  ", width, muted);
                    } else {
                        self.hit_rows = push_choices(
                            &mut rows,
                            &options,
                            self.selected,
                            width,
                            available,
                            accent,
                            muted,
                        );
                    }
                    if matches!(self.mode, Mode::Gpus) {
                        self.gpus
                            .as_mut()
                            .expect("GPU page")
                            .locate_sliders(&rows, &self.hit_rows);
                    }
                    rows.extend(note_rows);
                    rows.push(Line::raw(""));
                    rows.push(footer);
                }
                Mode::Theme(menu) => {
                    let room = usize::from(height)
                        .saturating_sub(2 + error_height(self.error.as_deref(), width, muted));
                    let (lines, hits) = menu.rows_with(width, room, keys);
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
                    rows.push(hint(&[(cancel, "cancel")], muted));
                }
                Mode::Note(title, explanation) => {
                    push_text(&mut rows, title, " ", width, accent);
                    rows.push(Line::raw(""));
                    push_text(&mut rows, explanation, " ", width, muted);
                    rows.push(Line::raw(""));
                    rows.push(hint(&[(cancel, "cancel")], muted));
                }
                Mode::Prompt(_) => {
                    self.prompt_rows(&mut rows, (width, height), accent, muted, keys)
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
                    let mut shortcuts = vec![(keys.text(TuiInputSubmit), "submit")];
                    if !edit.field.single_line() {
                        let newline = if keys.configured(TuiInputNewLine) {
                            keys.text(TuiInputNewLine)
                        } else {
                            "shift+enter"
                        };
                        shortcuts.push((newline, "newline"));
                    }
                    shortcuts.push((cancel, "cancel"));
                    rows.push(hint(&shortcuts, muted));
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

    /// Saves the draft, or applies the saved settings when nothing
    /// changed. The save first waits for the saves of the rows that save
    /// at once still running or queued, since each tells the session
    /// about itself when it finishes; a save that started before that
    /// would find the terminal's own write in the file and refuse it as
    /// another client's change.
    fn save(&mut self) {
        self.start_save(false);
    }

    /// Save and apply the draft; with `probe`, then measure the context of
    /// the daemon that applied it.
    fn start_save(&mut self, probe: bool) {
        let draft = (self.draft != self.original).then(|| self.draft.clone());
        self.submit_save(draft, probe);
    }

    fn submit_save(&mut self, draft: Option<Draft>, probe: bool) {
        let session = Arc::clone(&self.session);
        let applies_saved = draft.is_none();
        let reviewed = draft
            .as_ref()
            .and_then(|edit| edit.fixed_rows)
            .filter(|rows| rows.remove)
            .map(|rows| FixedRows {
                remove: false,
                ..rows
            });
        self.submit_operation(applies_saved, reviewed, move |control| {
            if probe {
                session.save_and_probe(draft, control)
            } else {
                session.save_with_progress(draft, control)
            }
        });
    }

    fn submit_operation(
        &mut self,
        reload: bool,
        reviewed: Option<FixedRows>,
        start: impl FnOnce(SaveControl) -> crate::settings::SaveFuture + Send + 'static,
    ) {
        let (sender, receiver) = oneshot::channel();
        let (control, progress) = SaveControl::new();
        self.result = Some(PendingSave {
            result: receiver,
            control: control.clone(),
            progress,
        });
        let writes = self.writes.clone();
        tokio::spawn(async move {
            if let Some(mut writes) = writes {
                let cancelled = control.cancellation().clone();
                tokio::select! {
                    // Without the terminal's queue, nothing is left to wait for.
                    _ = writes.wait_for(|busy| !*busy) => {}
                    () = cancelled.cancelled() => {
                        let _ = sender.send(Outcome {
                            message: "Settings save cancelled.".into(),
                            close: false,
                            profile: None,
                            saved: None,
                            appearance: None,
                            theme: None,
                            reload: false,
                        });
                        return;
                    }
                }
            }
            let mut outcome = match start(control).await {
                Ok(applied) => Outcome {
                    message: applied.message,
                    close: applied.retry.is_none(),
                    profile: applied.profile,
                    saved: applied.retry,
                    appearance: None,
                    theme: None,
                    reload,
                },
                Err(message) => Outcome {
                    message,
                    close: false,
                    profile: None,
                    saved: None,
                    appearance: None,
                    theme: None,
                    reload: false,
                },
            };
            // A partial save can return a newer plan, or the revision
            // already saved before a service activation failed.
            if !outcome.close
                && reviewed.is_some()
                && outcome
                    .saved
                    .as_ref()
                    .is_none_or(|saved| saved.fixed_rows == reviewed)
            {
                outcome
                    .message
                    .push_str(" Choose the plan change again to retry it.");
            }
            let _ = sender.send(outcome);
        });
    }
}

impl Draft {
    /// A partial save advances the host's baseline to the merged file. A
    /// second save must retry only our edits. Sending an unchanged row from
    /// the old draft could otherwise undo a permission restriction saved
    /// by another terminal.
    fn refresh_unchanged(&mut self, before: &Self, saved: &Self) {
        macro_rules! refresh {
            ($($field:ident $(.$part:ident)*),+ $(,)?) => {
                $(if self.$field$(.$part)* == before.$field$(.$part)* {
                    self.$field$(.$part)*.clone_from(&saved.$field$(.$part)*);
                })+
            };
        }
        refresh!(
            model_alias,
            lightpanda,
            gent_enabled,
            extensions,
            auto_update,
            external_inference_slots,
            fixed_rows,
            gpus,
            agents.permissions,
            agents.max_depth,
            agents.max_fan_out,
            agents.root_fan_out,
            agents.default_workspace,
            agents.encourage_side_agents,
            agents.job_reminder_minutes,
            agents.mail,
            system_prompt,
            appearance,
            skills_enabled,
            codex_skills,
            claude_skills,
            claude_plugin_skills,
            builtin_skills,
            disabled_skills,
            user_skills,
            project_skills,
            additional_skill_dirs,
            context.keep_recent_tokens,
            context.reconstruction_tokens,
            context.recent_tool_tokens,
            context.reserve_tokens,
            thinking_default,
            reasoning.budget_percent,
            reasoning.loop_guard,
            reasoning.loop_window_bytes,
            goals,
            auto_retry,
        );
        // An edit to one model must not undo a concurrent change to another.
        let mut dflash = saved.dflash.clone();
        for (model, enabled) in &mut dflash {
            if let Some(edit) = self.dflash.get(model)
                && Some(edit) != before.dflash.get(model)
            {
                *enabled = *edit;
            }
        }
        self.dflash = dflash;
        if let (Some(edit), Some(old), Some(new)) = (
            &mut self.managed_omlx,
            before.managed_omlx,
            saved.managed_omlx,
        ) {
            if (edit.automatic, edit.instances) == (old.automatic, old.instances) {
                edit.automatic = new.automatic;
                edit.instances = new.instances;
            }
            if edit.os_reserve_percent == old.os_reserve_percent {
                edit.os_reserve_percent = new.os_reserve_percent;
            }
            if edit.idle_timeout_seconds == old.idle_timeout_seconds {
                edit.idle_timeout_seconds = new.idle_timeout_seconds;
            }
            if edit.memory == old.memory {
                edit.memory = new.memory;
            }
        } else {
            refresh!(managed_omlx);
        }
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

pub(super) fn hint(entries: &[(&str, &str)], muted: Style) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (index, &(key, action)) in entries
        .iter()
        .filter(|(key, _)| !key.is_empty())
        .enumerate()
    {
        if index > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(key.to_owned(), muted));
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

/// Shared by settings saves and a terminal model download. The second
/// result says whether the newest notice, detail and cancel hint fit.
pub(super) fn progress_rows(
    state: &SaveStatus,
    model: &str,
    (width, height): (u16, u16),
    (accent, muted): (Style, Style),
    cancel: &str,
    error: Option<&str>,
) -> (Vec<Line<'static>>, bool) {
    let mut rows = vec![Line::raw("")];
    let mut padding_taken = 0;
    let mut complete = false;
    match state {
        SaveStatus::Preparing => push_text(&mut rows, "Preparing settings...", " ", width, accent),
        SaveStatus::Applying => push_text(
            &mut rows,
            "Applying shared Quip settings...",
            " ",
            width,
            accent,
        ),
        SaveStatus::ChangingPlan(step) => {
            push_text(&mut rows, "Changing capacity plan…", " ", width, accent);
            push_words(&mut rows, step, " ", width, muted);
        }
        SaveStatus::Cancelling => push_text(&mut rows, "Cancelling...", " ", width, muted),
        SaveStatus::Transfer {
            phase,
            percent,
            detail,
            notices,
        } => {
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
            let fixed = 2 + title.len() + progress.len() + 1 + error_height(error, width, muted);
            let (notice, taken, whole) = notice_rows(
                notices,
                width,
                usize::from(height).saturating_sub(fixed),
                2,
                muted,
            );
            complete = whole && !detail.is_empty();
            padding_taken = taken;
            if padding_taken == 2 {
                rows.clear();
            }
            rows.extend(title);
            rows.extend(notice);
            rows.extend(progress);
        }
    }
    if matches!(
        state,
        SaveStatus::Preparing | SaveStatus::Transfer { .. } | SaveStatus::ChangingPlan(_)
    ) {
        rows.push(hint(&[(cancel, "cancel")], muted));
    }

    if let Some(error) = error {
        rows.push(Line::raw(""));
        push_text(&mut rows, error, " ", width, muted);
    }
    if padding_taken == 0 {
        rows.push(Line::raw(""));
    }
    complete &= rows.len() <= usize::from(height)
        && rows.iter().all(|line| line.width() <= usize::from(width));
    (rows, complete)
}

/// A transfer's `notices` in at most `budget` rows, and how many of the
/// body's `padding` blank rows they also take, plus whether the newest
/// notice is present in full. The newest message comes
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
) -> (Vec<Line<'static>>, usize, bool) {
    let Some((newest, earlier)) = notices.split_last() else {
        return (Vec::new(), 0, false);
    };
    let mut last = Vec::new();
    push_words(&mut last, newest, " ", width, style);
    let room = (budget + padding).max(1);
    let whole = !last.is_empty() && last.len() <= room;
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
    (rows, taken, whole)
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

impl super::App {
    /// A completed download makes the choice selectable. Preserve unrelated
    /// draft edits and leave the default unchanged until an explicit save.
    pub(super) fn refresh_settings_download(&mut self) -> bool {
        let Some(modal) = &mut self.settings else {
            return false;
        };
        let mut changed = false;
        modal.downloading.retain(|id, download| {
            let Some(verified) = self.models.installs.settings_download_result(id, *download)
            else {
                return true;
            };
            if verified && let Some(model) = modal.models.iter_mut().find(|model| model.id == *id) {
                model.installed = true;
                changed = true;
            }
            false
        });
        changed
    }

    /// Carries out what a key or click in the settings panel asks.
    pub(super) fn settings_effect(
        &mut self,
        effect: Effect,
        actions: &tokio::sync::mpsc::Sender<super::Action>,
    ) {
        match effect {
            Effect::Stay => {}
            Effect::Close => self.settings = None,
            Effect::Download(model) => self.download_settings_model(model, actions),
            Effect::Probe => {
                self.settings = None;
                self.open_probe_plan(actions);
            }
            Effect::Change { setting, previous } => self.change_preference(setting, previous),
            Effect::InspectPrompt => {
                if let Some(modal) = &mut self.settings {
                    modal
                        .inspection
                        .read(self.session.as_ref().map(|s| s.id), actions);
                }
            }
            Effect::OpenLevels => {
                let state = self.models.state();
                if let Some(modal) = &mut self.settings {
                    modal.open_levels(state);
                }
            }
            Effect::Level {
                model,
                level,
                previous,
            } => self.change_model_level(model, level, previous, actions),
            Effect::EditPrompt => self.edit_long_prompt(),
        }
    }

    /// Ctrl+S in `/thinking`: opens `/settings` on the default thinking
    /// level list with `level` selected, which saves with the draft, and
    /// says whether it opened. When it did not, the status says why.
    pub(super) fn open_default_thinking(&mut self, level: ThinkingLevel) -> bool {
        self.open_settings();
        let Some(modal) = &mut self.settings else {
            return false;
        };
        self.models.modal = None;
        modal.open_thinking(level);
        true
    }

    /// Set as default in the panel or after installation opens `/settings`
    /// on the requested model. The status explains a refusal.
    pub(super) fn open_settings_model(&mut self, model: &str) -> bool {
        self.open_settings();
        let Some(modal) = &mut self.settings else {
            return false;
        };
        // The saved backend or installed files can change while the chat
        // waits for its model receipt. Never preselect a different default.
        if modal.draft.managed_omlx.is_none()
            || !modal
                .models
                .iter()
                .any(|entry| entry.id == model && entry.installed)
        {
            self.settings = None;
            self.status = format!(
                "{} is unavailable as a default. Check /settings.",
                safe_text(model)
            );
            return false;
        }
        self.models.modal = None;
        modal.open_model(model);
        true
    }

    /// Ctrl+S on a Claude or Codex model's effort in `/thinking`: opens
    /// `/settings` on that model's own page of the thinking level per
    /// model with `effort` selected, since `[thinking].default` does not
    /// reach those models. Says whether it opened; when it did not, the
    /// status says why.
    pub(super) fn open_model_effort(&mut self, model: &str, effort: &str) -> bool {
        self.open_settings();
        if self.settings.is_none() {
            return false;
        }
        self.models.modal = None;
        let state = self.models.state();
        if let Some(modal) = &mut self.settings {
            modal.open_model_level(state, model, effort);
        }
        true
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
        theme: None,
        reload: false,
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

/// The fixture settings file as a source, for other tests of the app.
#[cfg(test)]
pub(super) fn test_source() -> Arc<dyn Source> {
    Arc::new(tests::fixture(false).0)
}

/// A managed oMLX host's settings as a source, for other tests of the app.
#[cfg(test)]
pub(super) fn managed_source() -> Arc<dyn Source> {
    Arc::new(tests::memory_modal(&[2], &[2]).0)
}

#[cfg(test)]
mod tests {
    mod gpus;
    mod plans;
    mod search;

    use super::*;
    use crate::settings::{
        Applied, Backend, BackendMode, Configured, InstanceRow, ManagedOmlxDraft, SaveFuture,
    };
    use quip_types::{ContextBudget, ContextClamp, ContextPolicyView};
    use std::sync::Mutex;

    /// How long the CLI says a Mac probe takes.
    const MAC_PROBE: &str = "about 8 minutes, limit 15 minutes or 45 on a slow retry";

    pub(super) struct Host {
        initial: Draft,
        max_instances: Option<u32>,
        instance_report: Option<InstanceReport>,
        memory: Option<MemoryChoices>,
        hardware_probe: Option<String>,
        overview: Overview,
        session: Arc<HostSession>,
        /// `/model` installed the second model.
        standard_installed: bool,
    }

    struct HostSession {
        plans: Option<Arc<crate::settings::ReadPlans>>,
        inventory: Mutex<Option<crate::settings::GpuFuture>>,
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
                        installed: true,
                    },
                    ModelSummary {
                        id: "qwen4-standard",
                        name: "Qwen4 35B A3B Standard (8-bit)",
                        installed: self.standard_installed,
                    },
                ],
                max_instances: self.max_instances,
                instance_report: self.instance_report.clone(),
                memory: self.memory.clone(),
                hardware_probe: self.hardware_probe.clone(),
                session: self.session.clone(),
                theme_paths: Vec::new(),
                preferences: Default::default(),
                overview: self.overview.clone(),
            })
        }
    }

    impl Session for HostSession {
        fn measured_plans(self: Arc<Self>) -> Option<Arc<crate::settings::ReadPlans>> {
            self.plans.clone()
        }

        fn model_setup_command(&self, model: &str) -> Option<String> {
            Some(format!("quip setup --linux-candidate --model {model}"))
        }

        fn gpus(&self) -> Option<crate::settings::GpuFuture> {
            self.inventory.lock().unwrap().take()
        }

        fn gpus_for_draft(&self, _draft: &Draft) -> Option<crate::settings::GpuFuture> {
            self.gpus()
        }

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
                gent_enabled: true,
                system_prompt: "one\tline".into(),
                skills_enabled: true,
                codex_skills: true,
                claude_skills: true,
                claude_plugin_skills: true,
                builtin_skills: true,
                user_skills: true,
                project_skills: true,
                ..Draft::default()
            },
            max_instances: None,
            instance_report: None,
            memory: None,
            hardware_probe: None,
            overview: Overview::default(),
            session: Arc::new(HostSession {
                plans: None,
                inventory: Mutex::new(None),
                saved: Mutex::new(Vec::new()),
                probed: Mutex::new(Vec::new()),
                fail,
            }),
            standard_installed: true,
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

    /// Moves to a row of the main page by what it is and presses Enter.
    fn select_row(modal: &mut Modal, row: MainRow) {
        assert!(matches!(modal.mode, Mode::Main));
        let index = modal.main_index(row);
        select(modal, index);
    }

    fn option(modal: &Modal, row: MainRow) -> String {
        modal.main_options()[modal.main_index(row)].clone()
    }

    fn screen(modal: &mut Modal, width: u16, height: u16) -> Vec<String> {
        let (rows, _) = modal.rows(width, height, Style::default(), Style::default());
        rows.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn mouse_wheel_steps_work_with_both_selection_keys_rebound() {
        use crate::keymap::{KeyId, Platform};
        let (_, mut modal) = fixture(false);
        let map = Keymap::new(
            Platform::default(),
            vec![
                (TuiSelectUp, vec![KeyId::parse("f1").unwrap()]),
                (TuiSelectDown, vec![KeyId::parse("f2").unwrap()]),
            ],
        );
        let first = modal.selected;
        modal.key_with(key(KeyCode::Down), &map);
        assert_eq!(modal.selected, first);
        modal.wheel(true);
        assert_eq!(modal.selected, first + 1);
        modal.key_with(key(KeyCode::Up), &map);
        assert_eq!(modal.selected, first + 1);
        modal.key_with(key(KeyCode::F(1)), &map);
        assert_eq!(modal.selected, first);
        modal.key_with(key(KeyCode::F(2)), &map);
        assert_eq!(modal.selected, first + 1);
        modal.wheel(false);
        assert_eq!(modal.selected, first);
    }

    #[test]
    fn tabs_preserve_drafts_and_show_only_the_skills_in_the_request() {
        let (_, mut modal) = fixture(false);
        assert_eq!(modal.key(key(KeyCode::Tab)), Effect::Stay);
        assert_eq!(modal.tab, Tab::Model);
        assert_eq!(modal.key(key(KeyCode::Right)), Effect::InspectPrompt);
        assert_eq!(modal.tab, Tab::Prompt);
        let (tx, mut receiver) = tokio::sync::mpsc::channel(1);
        let id = quip_types::SessionId::new();
        modal.inspection.read(Some(id), &tx);
        let super::super::Action::InspectPrompt { session_id, reply } =
            receiver.try_recv().unwrap()
        else {
            panic!()
        };
        assert_eq!(session_id, id);
        reply
            .send(Ok(quip_types::PromptInspection {
                model: "local".into(),
                source: "Latest request".into(),
                prompt: "A measured instruction".into(),
                prompt_bytes: 22,
                skills: vec!["build".into(), "review".into()],
                tokens: Some(432),
                skill_tokens: Some(64),
                token_note: "Includes role formatting.".into(),
            }))
            .unwrap();
        assert!(modal.progress_changed());
        let content = screen(&mut modal, 100, 32).join("\n");
        assert!(content.contains("432 tokens"), "{content}");
        assert!(content.contains("Advertised skills (2) · 64 tokens"));
        modal.key(key(KeyCode::Enter));
        assert!(
            screen(&mut modal, 100, 32)
                .join("\n")
                .contains("A measured instruction")
        );
        modal.key(key(KeyCode::Esc));
        select_row(&mut modal, MainRow::AdvertisedSkills);
        let list = screen(&mut modal, 100, 32).join("\n");
        assert!(
            list.contains("1. build") && list.contains("2. review"),
            "{list}"
        );
        modal.key(key(KeyCode::Esc));
        let enabled = modal.draft.skills_enabled;
        select_row(&mut modal, MainRow::SkillDiscovery);
        modal.key(key(KeyCode::Right));
        assert_eq!(modal.tab, Tab::Tools);
        select_row(&mut modal, MainRow::Gent);
        assert!(!modal.draft.gent_enabled);
        assert_eq!(modal.key(key(KeyCode::Left)), Effect::InspectPrompt);
        assert_ne!(modal.draft.skills_enabled, enabled);
        assert!(!modal.draft.gent_enabled);
    }

    #[test]
    fn prompt_tab_clicks_report_a_missing_request_without_an_estimate() {
        let (_, mut modal) = fixture(false);
        let lines = screen(&mut modal, 100, 32);
        let x = lines[2].find("Prompt & skills").unwrap();
        assert!(!modal.clickable_at(0, 2));
        assert!(modal.clickable_at(x as u16, 2));
        assert_eq!(modal.click_at(x as u16, 2), Effect::InspectPrompt);
        let (tx, _) = tokio::sync::mpsc::channel(1);
        modal.inspection.read(None, &tx);
        let content = screen(&mut modal, 60, 26).join("\n");
        assert!(
            content.contains("Send a message first") && !content.contains("0 tokens"),
            "{content}"
        );
        assert!(
            screen(&mut modal, 32, 20)
                .iter()
                .any(|line| line.contains("[Prompt & skills]"))
        );
    }

    #[test]
    fn settings_separates_rows_and_preserves_the_external_alias() {
        let (host, mut modal) = fixture(false);
        let (rows, cursor) = modal.rows(100, 34, Style::default(), Style::default());
        assert_eq!(cursor, Some((2, 4)));
        let text = rows
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();
        assert_eq!(text[1], " Quip settings");
        assert!(text[2].contains("[All]") && text[2].contains("Prompt & skills"));
        assert_eq!(text[3], " /quip-test-config/settings.toml");
        assert_eq!(text[4], "> ");
        assert_eq!(text[5], "");
        assert!(text[6].starts_with(" ▸ External model") && text[6].ends_with("local-qwen4"));
        assert_eq!(text[7], "");
        assert!(text[8].contains("Separate model instances"));
        assert!(text.iter().any(|row| row.contains("[✔]  Codex skills")));
        let skills: Vec<_> = text
            .iter()
            .filter(|row| row.contains(" skills") && row.contains("✔"))
            .map(|row| row.trim_start_matches([' ', '▸']).trim_end())
            .collect();
        assert_eq!(
            skills,
            [
                "[✔]  Codex skills",
                "[✔]  Claude skills",
                "[✔]  Claude plugin skills",
                "[✔]  User skills",
                "[✔]  Project skills",
            ]
        );
        select_row(&mut modal, MainRow::Model);
        assert_eq!(modal.model_options().len(), 3);
        assert_eq!(
            modal.list_page().unwrap().title,
            "External model and managed engine setup"
        );
        modal.key(key(KeyCode::Enter));
        assert!(modal.draft == host.initial);
        assert!(
            modal
                .error
                .as_deref()
                .unwrap()
                .contains("quip setup --linux-candidate --model qwen4-abliterated")
        );
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Stay);
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Close);
    }

    #[test]
    fn mac_ram_reserve_is_editable_on_the_model_tab() {
        let (_, mut modal) = measured_modal();
        modal.tab = Tab::Model;
        assert!(modal.main_rows().contains(&MainRow::OsReserve));
        assert_eq!(
            option(&modal, MainRow::OsReserve),
            "Memory for the OS and other apps: 25% of unified memory"
        );
        for invalid in ["100", "1.5", "-2", "5%%"] {
            select_row(&mut modal, MainRow::OsReserve);
            modal.paste(invalid);
            modal.key(key(KeyCode::Enter));
            assert!(modal.error.is_some());
            modal.key(key(KeyCode::Esc));
            assert_eq!(modal.draft.managed_omlx.unwrap().os_reserve_percent, 25);
        }
        select_row(&mut modal, MainRow::OsReserve);
        modal.paste("30%");
        modal.key(key(KeyCode::Enter));
        assert_eq!(modal.draft.managed_omlx.unwrap().os_reserve_percent, 30);
        assert_eq!(modal.original.managed_omlx.unwrap().os_reserve_percent, 25);
    }

    #[test]
    fn managed_picker_edits_the_catalog_ram_slots_and_idle_input() {
        let (mut host, _) = fixture(false);
        host.initial.model_alias = Some("qwen4-abliterated".into());
        host.initial.managed_omlx = Some(ManagedOmlxDraft {
            instances: NonZeroU32::MIN,
            automatic: true,
            idle_timeout_seconds: 900,
            os_reserve_percent: 25,
            memory: MemoryMode::Resident,
        });
        host.max_instances = Some(3);
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let mut modal = Modal::open(&host, &paths, None).unwrap();
        assert_eq!(
            option(&modal, MainRow::Instances),
            "Separate model instances: Automatic (up to 1, RAM limit 3)"
        );
        assert_eq!(
            option(&modal, MainRow::IdleUnload),
            "Unload after idle: 900 seconds"
        );

        select_row(&mut modal, MainRow::Model);
        assert_eq!(modal.model_options().len(), 2);
        assert!(modal.model_options()[0].ends_with(" (saved)"));
        select(&mut modal, 1);
        assert_eq!(modal.draft.model_alias.as_deref(), Some("qwen4-standard"));
        assert!(modal.model_options()[0].ends_with(" (saved)"));
        assert!(modal.model_options()[1].ends_with(" (selected)"));

        select_row(&mut modal, MainRow::Instances);
        let (rows, _) = modal.rows(100, 32, Style::default(), Style::default());
        let labels: Vec<_> = rows.into_iter().map(|line| line.to_string()).collect();
        assert_eq!(
            &labels[3..10],
            [" ▸ Automatic", "", "   1", "", "   2", "", "   3"]
        );
        select(&mut modal, 3);
        assert_eq!(modal.draft.managed_omlx.unwrap().instances.get(), 3);

        select_row(&mut modal, MainRow::IdleUnload);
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

        select_row(&mut modal, MainRow::IdleUnload);
        modal.paste("0");
        modal.key(key(KeyCode::Enter));
        assert_eq!(modal.draft.managed_omlx.unwrap().idle_timeout_seconds, 0);
        assert_eq!(
            option(&modal, MainRow::IdleUnload),
            "Unload after idle: never"
        );
        assert!(host.session.saved.lock().unwrap().is_empty());
    }

    /// The Model row offers the installed models (design section 7.5): one
    /// `/model` has not installed is marked and refused, and the draft
    /// keeps its model.
    #[test]
    fn the_model_row_marks_and_refuses_a_model_that_is_not_installed() {
        let (mut host, _) = fixture(false);
        host.initial.model_alias = Some("qwen4-abliterated".into());
        host.initial.managed_omlx = Some(ManagedOmlxDraft {
            instances: NonZeroU32::MIN,
            automatic: true,
            idle_timeout_seconds: 900,
            os_reserve_percent: 25,
            memory: MemoryMode::Resident,
        });
        host.standard_installed = false;
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let mut modal = Modal::open(&host, &paths, None).unwrap();
        select_row(&mut modal, MainRow::Model);
        assert_eq!(
            modal.model_options(),
            [
                "Qwen4 35B A3B Uncensored (8-bit) (saved)",
                "Qwen4 35B A3B Standard (8-bit) · Not downloaded",
            ]
        );
        select(&mut modal, 1);
        assert!(matches!(modal.mode, Mode::Model));
        assert_eq!(
            modal.draft.model_alias.as_deref(),
            Some("qwen4-abliterated")
        );
        assert_eq!(
            modal.error.as_deref(),
            Some("Qwen4 35B A3B Standard (8-bit) needs a download before you can select it.")
        );
        // The saved model stays choosable.
        select(&mut modal, 0);
        assert_eq!(
            modal.draft.model_alias.as_deref(),
            Some("qwen4-abliterated")
        );
        assert!(host.session.saved.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dflash_toggles_only_the_highlighted_model_without_selecting_it() {
        let (host, mut modal) = memory_modal(&[2], &[2]);
        let standard = "muse-glimmer-1-5-standard";
        let qad = "muse-glimmer-1-5-qad-abliterated";
        for (id, installed) in [(standard, true), (qad, false)] {
            modal.models.push(ModelSummary {
                id,
                name: id,
                installed,
            });
            modal.original.dflash.insert(id.into(), true);
        }
        modal.draft = modal.original.clone();
        select_row(&mut modal, MainRow::Model);
        assert!(!text(&mut modal).join(" ").contains("DFlash-2"));
        modal.key(key(KeyCode::Char('f')));
        assert!(modal.draft == modal.original);

        modal.selected = 2;
        assert!(
            text(&mut modal)
                .join(" ")
                .contains("DFlash-2 on · f to toggle")
        );
        modal.key(key(KeyCode::Down));
        let shown = text(&mut modal).join(" ");
        assert!(shown.contains("DFlash-2 on · f to toggle"));
        assert!(shown.contains("d to download"));
        assert_eq!(modal.key(key(KeyCode::Char('f'))), Effect::Stay);
        assert_eq!(modal.selected, 3);
        assert!(
            text(&mut modal)
                .join(" ")
                .contains("DFlash-2 off · f to toggle")
        );
        assert!(!modal.draft.dflash[qad]);
        assert!(modal.draft.dflash[standard]);
        assert_eq!(modal.draft.model_alias, modal.original.model_alias);
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Stay);
        assert!(host.session.saved.lock().unwrap().is_empty());
        select_row(&mut modal, MainRow::Save);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while modal.take_outcome().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let saved = host.session.saved.lock().unwrap();
        assert!(matches!(saved.as_slice(), [Some(draft)]
            if !draft.dflash[qad] && draft.dflash[standard]
                && draft.model_alias == host.initial.model_alias));
    }

    #[test]
    fn dflash_honors_rebinding_and_refreshes_unchanged_models_after_partial_save() {
        use crate::keymap::Action::AppModelsDflash;
        let (_, mut modal) = memory_modal(&[2], &[2]);
        let standard = "muse-glimmer-1-5-standard";
        let qad = "muse-glimmer-1-5-qad-abliterated";
        modal.models.push(ModelSummary {
            id: standard,
            name: standard,
            installed: true,
        });
        modal.original.dflash = [(standard.into(), false), (qad.into(), true)].into();
        modal.draft = modal.original.clone();
        select_row(&mut modal, MainRow::Model);
        modal.selected = 2;
        let map = Keymap::test_bindings(&[(AppModelsDflash, "f5")]);
        modal.key_with(key(KeyCode::Char('f')), &map);
        assert!(!modal.draft.dflash[standard]);
        modal.key_with(key(KeyCode::F(5)), &map);
        let mut newer = modal.original.clone();
        newer.dflash.insert(qad.into(), false);
        modal.draft.refresh_unchanged(&modal.original, &newer);
        assert!(modal.draft.dflash[standard]);
        assert!(!modal.draft.dflash[qad]);
    }

    #[tokio::test]
    async fn download_from_settings_preserves_the_draft_and_unlocks_the_verified_model() {
        use crate::{
            app::models::{
                install::tests::job,
                tests::{curated, managed_panel},
            },
            network::{Action, ModelJobs, ModelJobsUpdate},
            settings::CatalogModelState,
        };
        use quip_types::{ModelJobId, ModelJobPhase};
        let (mut host, _) = memory_modal(&[2], &[2]);
        host.standard_installed = false;
        host.initial.model_alias = Some("qwen4-abliterated".into());
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let mut modal = Modal::open(&host, &paths, None).unwrap();
        modal.draft.system_prompt = "unsaved prompt".into();
        select_row(&mut modal, MainRow::Model);
        modal.selected = 1;
        assert!(text(&mut modal).join(" ").contains("d to download"));
        let mut app = managed_panel(CatalogModelState::NotDownloaded);
        app.settings = Some(modal);
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        app.key(key(KeyCode::Char('d')), &tx);
        let mut request = None;
        while let Ok(message) = rx.try_recv() {
            if let Action::ModelJobs(ModelJobs::Install(install, None)) = message {
                assert!(request.is_none());
                assert_eq!(install.model, "qwen4-standard");
                request = Some(install.command_id);
            }
        }
        let id = ModelJobId::new();
        app.model_jobs_update(ModelJobsUpdate::InstallJob(
            request.unwrap(),
            Box::new(job(id, ModelJobPhase::Downloading)),
        ));
        assert!(
            app.install_rows(90, 24)
                .unwrap()
                .iter()
                .any(|row| row.to_string().contains("19%"))
        );
        assert!(!app.refresh_settings_download());
        let mouse = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollUp,
            column: 1,
            row: 1,
            modifiers: KeyModifiers::NONE,
        };
        assert!(!app.mouse(mouse, &tx));
        app.event(crossterm::event::Event::Paste("hidden".into()), &tx);
        assert_eq!(app.settings.as_ref().unwrap().selected, 1);
        app.model_jobs_update(ModelJobsUpdate::Jobs(vec![job(
            id,
            ModelJobPhase::Installed,
        )]));
        app.set_model_catalog(Some(curated(CatalogModelState::Installed)));
        app.refresh_settings_download();
        app.key(key(KeyCode::Esc), &tx);
        let modal = app.settings.as_mut().unwrap();
        assert_eq!(modal.draft.system_prompt, "unsaved prompt");
        assert_eq!(
            modal.draft.model_alias.as_deref(),
            Some("qwen4-abliterated")
        );
        assert!(modal.models[1].installed);
        modal.remote_host = Some("workstation".into());
        select(modal, 1);
        assert_eq!(modal.draft.model_alias.as_deref(), Some("qwen4-standard"));
        assert!(option(modal, MainRow::Instances).contains("save and reopen"));
        assert!(host.session.saved.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_model_shortcut_saves_the_new_default_only_on_settings_save() {
        use crate::app::{
            models::tests::installed_state,
            tests::{attached, chat_model_update, sent_change},
        };
        let (host, _) = memory_modal(&[2], &[2]);
        let session = host.session.clone();
        let mut app = attached();
        let mut state = installed_state(&app);
        chat_model_update(&mut app, &state, None);
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        app.command("/model standard", &tx);
        app.paths = Some(RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap());
        app.settings_source = Some(Arc::new(host));
        app.key(
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            &tx,
        );
        let change = sent_change(&mut rx);
        assert_eq!(
            change,
            quip_types::ChatModelChange::Model("qwen4-standard".into())
        );
        state.display.model = "qwen4-standard".into();
        state.preferences.revision += 1;
        chat_model_update(&mut app, &state, Some(change));
        let modal = app.settings.as_mut().unwrap();
        assert_eq!(
            modal.draft.model_alias.as_deref(),
            Some("qwen4-abliterated")
        );
        let mut expected = modal.draft.clone();
        assert_eq!(modal.key(key(KeyCode::Enter)), Effect::Stay);
        expected.model_alias = Some("qwen4-standard".into());
        assert!(modal.draft == expected);
        assert!(session.saved.lock().unwrap().is_empty());
        select_row(modal, MainRow::Save);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while modal.take_outcome().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(session.saved.lock().unwrap().as_slice() == [Some(expected)]);
        assert!(session.probed.lock().unwrap().is_empty());
    }

    #[test]
    fn only_valid_edits_change_the_draft() {
        let (host, mut modal) = fixture(false);
        select_row(&mut modal, MainRow::Prompt);
        modal.key(key(KeyCode::Enter));
        assert_eq!(modal.draft.system_prompt, host.initial.system_prompt);
        select_row(&mut modal, MainRow::SkillDirectories);
        modal.paste("relative/prompt");
        modal.key(key(KeyCode::Enter));
        assert!(modal.error.is_some());
        assert!(modal.draft.additional_skill_dirs.is_empty());
        modal.key(key(KeyCode::Esc));
        select_row(&mut modal, MainRow::CodexSkills);
        assert!(!modal.draft.codex_skills);
        select_row(&mut modal, MainRow::UserSkills);
        assert!(!modal.draft.user_skills);
        assert_eq!(option(&modal, MainRow::UserSkills), "[ ]  User skills");
        select_row(&mut modal, MainRow::ProjectSkills);
        assert!(!modal.draft.project_skills);
        assert_eq!(
            option(&modal, MainRow::ProjectSkills),
            "[ ]  Project skills"
        );
        assert!(modal.draft.claude_skills && modal.draft.skills_enabled);
        assert!(host.session.saved.lock().unwrap().is_empty());
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Close);
    }

    #[test]
    fn a_plugin_preference_survives_toggling_claude_skills() {
        let (_, mut modal) = fixture(false);
        select_row(&mut modal, MainRow::ClaudeSkills);
        assert_eq!(
            option(&modal, MainRow::ClaudePluginSkills),
            "[✔]  Claude plugin skills (requires Claude skills)"
        );
        select_row(&mut modal, MainRow::ClaudePluginSkills);
        assert!(!modal.draft.claude_plugin_skills && !modal.draft.claude_skills);
        modal.key(key(KeyCode::Char(' ')));
        assert!(modal.draft.claude_plugin_skills && !modal.draft.claude_skills);
        select_row(&mut modal, MainRow::ClaudeSkills);
        assert_eq!(
            option(&modal, MainRow::ClaudePluginSkills),
            "[✔]  Claude plugin skills"
        );
    }

    #[test]
    fn disabled_skill_edits_keep_exact_names_and_support_cancel_and_clear() {
        let (host, mut modal) = fixture(false);
        select_row(&mut modal, MainRow::DisabledSkills);
        modal.paste("Case\r\n\r\n one name \r\nCase\n雪\n");
        modal.key(key(KeyCode::Enter));
        assert_eq!(
            modal.draft.disabled_skills,
            ["Case", " one name ", "Case", "雪"]
        );
        assert_eq!(
            option(&modal, MainRow::DisabledSkills),
            "Disabled skills: 4"
        );
        select_row(&mut modal, MainRow::DisabledSkills);
        let (editor, kind) = modal.input_editor().unwrap();
        assert_eq!(kind, "settings-disabled-skills");
        assert_eq!(editor.text(), "Case\n one name \nCase\n雪");
        modal.paste("changed");
        modal.key(key(KeyCode::Esc));
        assert_eq!(modal.draft.disabled_skills.last().unwrap(), "雪");
        select_row(&mut modal, MainRow::DisabledSkills);
        let characters = modal.input_editor().unwrap().0.text().chars().count();
        for _ in 0..characters {
            modal.key(key(KeyCode::Backspace));
        }
        modal.key(key(KeyCode::Enter));
        assert!(modal.draft == host.initial);
        assert!(host.session.saved.lock().unwrap().is_empty());
    }

    #[test]
    fn invalid_disabled_skill_names_leave_the_editor_open_and_the_draft_intact() {
        let (host, mut modal) = fixture(false);
        for (input, detail) in [
            (format!("ok\n{}", "é".repeat(129)), "Line 2"),
            ("one\ttwo".into(), "Line 1"),
            ("name\n".repeat(1025), "1024"),
        ] {
            select_row(&mut modal, MainRow::DisabledSkills);
            modal.paste(&input);
            modal.key(key(KeyCode::Enter));
            assert!(modal.error.as_deref().unwrap().contains(detail));
            assert_eq!(modal.input_editor().unwrap().0.text(), input);
            assert!(modal.draft == host.initial);
            modal.key(key(KeyCode::Esc));
        }
        select_row(&mut modal, MainRow::DisabledSkills);
        modal.paste("re\0view");
        assert!(modal.error.as_deref().unwrap().contains("control"));
        assert!(modal.input_editor().unwrap().0.is_empty());
        modal.key(key(KeyCode::Esc));
        let boundary = "é".repeat(128);
        select_row(&mut modal, MainRow::DisabledSkills);
        modal.paste(&"name\n".repeat(1023));
        modal.paste(&boundary);
        modal.key(key(KeyCode::Enter));
        assert_eq!(modal.draft.disabled_skills.len(), 1024);
        assert_eq!(modal.draft.disabled_skills[1023], boundary);
    }

    #[test]
    fn partial_save_refreshes_only_unchanged_skill_preferences() {
        let (host, mut modal) = fixture(false);
        let mut saved = host.initial.clone();
        saved.builtin_skills = false;
        saved.claude_plugin_skills = false;
        saved.disabled_skills = vec!["theirs".into()];
        modal.draft.disabled_skills = vec!["ours".into()];
        modal.draft.refresh_unchanged(&modal.original, &saved);
        assert!(!modal.draft.claude_plugin_skills && !modal.draft.builtin_skills);
        assert_eq!(modal.draft.disabled_skills, ["ours"]);
        modal.draft.disabled_skills.clear();
        modal.draft.refresh_unchanged(&modal.original, &saved);
        assert!(modal.draft == saved);
    }

    #[test]
    fn gent_can_be_toggled_with_enter_and_space() {
        let (_, mut modal) = fixture(false);
        select_row(&mut modal, MainRow::Gent);
        assert_eq!(option(&modal, MainRow::Gent), "[ ]  Gent MCP");
        assert!(!modal.draft.gent_enabled);
        modal.key(key(KeyCode::Char(' ')));
        assert!(modal.draft.gent_enabled);
    }

    #[test]
    fn configured_lightpanda_can_be_disabled_in_the_draft() {
        let (_, mut modal) = fixture(false);
        modal.original.lightpanda = Some(true);
        modal.draft.lightpanda = Some(true);
        select_row(&mut modal, MainRow::Lightpanda);
        assert!(matches!(modal.mode, Mode::Main));
        assert_eq!(modal.selected, modal.main_index(MainRow::Lightpanda));
        assert_eq!(modal.draft.lightpanda, Some(false));
        assert_eq!(
            option(&modal, MainRow::Lightpanda),
            "[ ]  Lightpanda browsing"
        );
        modal.key(key(KeyCode::Char(' ')));
        assert_eq!(
            option(&modal, MainRow::Lightpanda),
            "[✔]  Lightpanda browsing"
        );
        assert_eq!(modal.original.lightpanda, Some(true));
    }

    #[test]
    fn agent_permissions_have_nested_navigation_and_keep_shell_within_file_access() {
        use quip_types::{AgentFileAccess, AgentPermissions, AgentWorkspaceChoice};
        let (host, mut modal) = fixture(false);
        select_row(&mut modal, MainRow::Agents);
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
        assert_eq!(modal.selected, modal.main_index(MainRow::Agents));
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Close);
        assert!(host.session.saved.lock().unwrap().is_empty());
    }

    #[test]
    fn side_agent_encouragement_toggles_the_default_without_changing_permissions() {
        let (_, mut modal) = fixture(false);
        select_row(&mut modal, MainRow::Agents);
        let options = modal.list_page().unwrap().options;
        assert_eq!(options.len(), agents::Page::Permissions.len());
        assert!(options[9].starts_with("[✔]  Encourage use of side agents by default"));
        assert!(options[9].contains("/model"));
        let before = modal.draft.agents;
        select(&mut modal, 9);
        assert!(!modal.draft.agents.encourage_side_agents);
        assert_eq!(modal.draft.agents.permissions, before.permissions);
        assert!(modal.list_page().unwrap().options[9].starts_with(UNCHECKED));
        modal.key(key(KeyCode::Char(' ')));
        assert_eq!(modal.draft.agents, before);
        select(&mut modal, 11);
        assert!(matches!(modal.mode, Mode::Main));
        assert_eq!(modal.selected, modal.main_index(MainRow::Agents));
    }

    #[test]
    fn automatic_root_limits_respect_mac_reserve_and_unknown_linux_placement() {
        let (_, mut mac) = measured_modal();
        mac.draft.managed_omlx.as_mut().unwrap().instances = std::num::NonZeroU32::new(7).unwrap();
        mac.max_instances = Some(3);
        select_row(&mut mac, MainRow::Agents);
        assert_eq!(
            mac.list_page().unwrap().options[8],
            "Children per root chat: Automatic (6) (20 total descendants)"
        );

        let (_, mut linux) = measured_modal();
        linux.draft.gpus = Some(crate::settings::GpuDraft::All);
        select_row(&mut linux, MainRow::Agents);
        assert_eq!(
            linux.list_page().unwrap().options[8],
            "Children per root chat: Automatic (based on available slots)"
        );
    }

    #[test]
    fn automatic_root_limits_show_the_external_inference_slots() {
        let (_, mut modal) = fixture(false);
        modal.draft.external_inference_slots = std::num::NonZeroU32::new(8);
        select_row(&mut modal, MainRow::Agents);
        assert_eq!(
            modal.list_page().unwrap().options[8],
            "Children per root chat: Automatic (16) (20 total descendants)"
        );
    }

    #[tokio::test]
    async fn automatic_root_limits_show_checked_mac_capacity_and_live_reductions() {
        use crate::network::Update;
        let mut app = crate::app::tests::attached();
        let (host, _) = fixture(false);
        app.paths = Some(RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap());
        app.settings_source = Some(Arc::new(host));
        app.update(Update::Pool(Some(quip_types::PoolStatus::default())));
        app.open_settings();
        let modal = app.settings.as_mut().unwrap();
        select_row(modal, MainRow::Agents);
        assert_eq!(
            modal.list_page().unwrap().options[8],
            "Children per root chat: Automatic (based on available slots)"
        );
        let mut label = |pool| {
            app.update(Update::Pool(pool));
            app.settings.as_ref().unwrap().list_page().unwrap().options[8].clone()
        };
        let reduced = quip_types::PoolStatus {
            max_requests: Some(7),
            waiting_for_idle: false,
        };
        assert_eq!(
            label(Some(reduced)),
            "Children per root chat: Automatic (14) (20 total descendants)"
        );
        assert_eq!(
            label(Some(quip_types::PoolStatus {
                waiting_for_idle: true,
                ..reduced
            })),
            "Children per root chat: Automatic (4) (20 total descendants)"
        );
        assert_eq!(
            label(None),
            "Children per root chat: Automatic (4) (20 total descendants)"
        );
    }

    #[test]
    fn job_reminders_accept_custom_minutes_or_off_and_keep_the_focused_row() {
        let (_, mut modal) = fixture(false);
        select_row(&mut modal, MainRow::Agents);
        let before = modal.draft.agents;
        assert_eq!(
            modal.list_page().unwrap().options[10],
            "Background job reminders: Every 30 min"
        );
        for invalid in ["0.5", "-1", "65536"] {
            select(&mut modal, 10);
            modal.paste(invalid);
            modal.key(key(KeyCode::Enter));
            assert!(modal.error.is_some());
            assert_eq!(modal.draft.agents, before);
            modal.key(key(KeyCode::Esc));
            assert_eq!(modal.selected, 10);
        }
        for (minutes, label) in [(7, "Every 7 min"), (0, "Off"), (30, "Every 30 min")] {
            select(&mut modal, 10);
            modal.paste(&minutes.to_string());
            modal.key(key(KeyCode::Enter));
            assert_eq!(modal.selected, 10);
            assert_eq!(modal.draft.agents.job_reminder_minutes, minutes);
            assert_eq!(
                modal.list_page().unwrap().options[10],
                format!("Background job reminders: {label}")
            );
        }
        assert_eq!(modal.draft.agents, before);
    }

    #[test]
    fn agent_limits_validate_before_returning_to_the_focused_row() {
        let (_, mut modal) = fixture(false);
        select_row(&mut modal, MainRow::Agents);
        for (row, invalid, valid) in [(4, "65", "64"), (5, "0", "16"), (8, "65", "12")] {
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
        assert_eq!(modal.draft.agents.root_fan_out.unwrap().get(), 12);
        select(&mut modal, 8);
        modal.key(key(KeyCode::Enter));
        assert_eq!(modal.draft.agents.root_fan_out, None);
        assert_eq!(modal.draft.agents.max_fan_out.get(), 64);
        assert_eq!(modal.draft.agents.max_depth.get(), 16);
    }

    #[test]
    fn keyboard_and_mouse_toggle_automatic_updates_on_the_focused_row() {
        let (_, mut modal) = fixture(false);
        modal.draft.auto_update = true;
        modal.original.auto_update = true;
        select_row(&mut modal, MainRow::AutoUpdate);
        assert_eq!(
            option(&modal, MainRow::AutoUpdate),
            "[ ]  Automatic Quip updates"
        );
        modal.key(key(KeyCode::Char(' ')));
        assert_eq!(
            option(&modal, MainRow::AutoUpdate),
            "[✔]  Automatic Quip updates"
        );

        assert!(
            modal
                .list_page()
                .unwrap()
                .note
                .unwrap()
                .contains("five minutes")
        );
        let auto_update = modal.main_index(MainRow::AutoUpdate);
        modal.rows(40, 18, Style::default(), Style::default());
        let &(row, _) = modal
            .hit_rows
            .iter()
            .find(|(_, index)| *index == auto_update)
            .unwrap();
        assert_eq!(modal.click(row as u16), Effect::Stay);
        assert_eq!(modal.selected, auto_update);
        assert!(!modal.draft.auto_update);
        assert!(modal.original.auto_update);
        assert!(
            modal
                .list_page()
                .unwrap()
                .note
                .unwrap()
                .contains("quip update")
        );
    }

    /// "Automatic model retry" comes right after "Automatic Quip updates",
    /// with the save and close rows after it. Space and a click change the
    /// draft and keep focus on the row, and a save sends the draft with it.
    #[tokio::test]
    async fn automatic_model_retry_follows_automatic_updates_and_toggles_in_place() {
        let (host, mut modal) = fixture(false);
        modal.draft.auto_retry = true;
        modal.original.auto_retry = true;
        let rows = modal.main_rows();
        let retry = modal.main_index(MainRow::AutoRetry);
        assert_eq!(rows[retry - 1], MainRow::AutoUpdate);
        assert_eq!(rows[retry + 1..], [MainRow::Save, MainRow::Close]);
        assert_eq!(
            option(&modal, MainRow::AutoRetry),
            "[✔]  Automatic model retry"
        );

        for _ in 0..retry {
            modal.key(key(KeyCode::Down));
        }
        assert_eq!(modal.selected, retry);
        modal.key(key(KeyCode::Char(' ')));
        assert_eq!(modal.selected, retry);
        assert!(!modal.draft.auto_retry && modal.original.auto_retry);
        assert_eq!(
            option(&modal, MainRow::AutoRetry),
            "[ ]  Automatic model retry"
        );
        assert_eq!(option(&modal, MainRow::Save), "Save and apply changes");
        modal.key(key(KeyCode::Char(' ')));
        assert_eq!(modal.selected, retry);
        assert!(modal.draft.auto_retry);
        assert_eq!(option(&modal, MainRow::Close), "Close");

        modal.rows(40, 40, Style::default(), Style::default());
        let &(row, _) = modal
            .hit_rows
            .iter()
            .find(|(_, index)| *index == retry)
            .unwrap();
        assert_eq!(modal.click(row as u16), Effect::Stay);
        assert_eq!(modal.selected, retry);
        assert!(!modal.draft.auto_retry);
        // The neighbouring checkbox is untouched.
        assert_eq!(modal.draft.auto_update, modal.original.auto_update);

        select_row(&mut modal, MainRow::Save);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while modal.take_outcome().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let saved = host.session.saved.lock().unwrap();
        assert!(matches!(saved.as_slice(), [Some(draft)] if !draft.auto_retry));
    }

    #[test]
    fn appearance_lists_its_rows_with_the_theme_and_the_default_keybindings_by_name() {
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
        let rows = shown(&mut modal);
        let theme = rows
            .iter()
            .position(|row| row.starts_with("   Theme"))
            .unwrap_or_else(|| panic!("{rows:?}"));
        assert_eq!(
            rows[theme..theme + 3],
            [
                "   Theme         system",
                "   Keybindings   defaults",
                "   Back to settings",
            ],
            "{rows:?}"
        );
        // The keybinding row is read only.
        select(&mut modal, AppearanceRow::Keybindings.index());
        assert!(matches!(modal.mode, Mode::Appearance));
        assert_eq!(modal.selected, AppearanceRow::Keybindings.index());
        // The Theme row opens the submenu, which returns to the Theme row.
        select(&mut modal, AppearanceRow::Theme.index());
        assert!(matches!(modal.mode, Mode::Theme(_)));
        modal.key(key(KeyCode::Esc));
        assert!(matches!(modal.mode, Mode::Appearance));
        assert_eq!(modal.selected, AppearanceRow::Theme.index());
        select(&mut modal, AppearanceRow::Back.index());
        assert!(matches!(modal.mode, Mode::Main));
        assert_eq!(modal.selected, modal.main_index(MainRow::Appearance));
    }

    #[test]
    fn the_transcript_preset_sets_thinking_and_every_switch_and_checkboxes_make_it_custom() {
        use quip_types::{Appearance, Collapse};
        let (_, mut modal) = fixture(false);
        select_row(&mut modal, MainRow::Appearance);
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

        // Enter on the preset row: full turns every switch off in the draft
        // and shows thinking, which saves at once as Show thinking does.
        let preset = |modal: &mut Modal| {
            while modal.selected != 2 {
                let step = if modal.selected < 2 {
                    KeyCode::Down
                } else {
                    KeyCode::Up
                };
                modal.key(key(step));
            }
            modal.key(key(KeyCode::Enter))
        };
        assert_eq!(
            preset(&mut modal),
            Effect::Change {
                setting: Setting::HideThinking,
                previous: "true".into(),
            }
        );
        assert_eq!(modal.draft.appearance, Appearance::full());
        assert!(modal.original.appearance.collapse.reads);
        assert!(!modal.original.appearance.hide_thinking);
        assert!(
            page(&mut modal)
                .iter()
                .any(|row| row.ends_with("Transcript full"))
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
        assert_eq!(
            preset(&mut modal),
            Effect::Change {
                setting: Setting::HideThinking,
                previous: "false".into(),
            }
        );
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
        select(&mut modal, AppearanceRow::Back.index());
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
                    theme: None,
                    reload: false,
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
            os_reserve_percent: 25,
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

    fn fixed_modal(measured: bool, limit: Option<u32>) -> (Host, Modal) {
        let (mut host, _) = memory_modal(&[2], &[1]);
        host.initial.fixed_rows = Some(FixedRows {
            requests: 4,
            window_tokens: 131_072,
            remove: false,
        });
        let mac = host.initial.managed_omlx.as_mut().unwrap();
        mac.automatic = true;
        mac.instances = NonZeroU32::MIN;
        host.max_instances = limit;
        if !measured {
            host.instance_report = None;
        }
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let modal = Modal::open(&host, &paths, None).unwrap();
        (host, modal)
    }

    #[test]
    fn a_saved_plan_stays_distinct_from_ordinary_capacity_and_defaults_to_keep() {
        let (host, mut modal) = fixed_modal(true, Some(3));
        assert_eq!(
            option(&modal, MainRow::Instances),
            "Saved plan: 4 concurrent requests at 131,072 tokens each on one copy"
        );
        assert!(option(&modal, MainRow::Probe).contains("ordinary capacity"));
        select_row(&mut modal, MainRow::Instances);
        assert_eq!(modal.selected, 0);
        assert!(text(&mut modal).join("\n").contains("quip doctor"));
        assert_eq!(modal.instance_options()[1], "Automatic (2)");
        select(&mut modal, 4);
        assert!(modal.error.as_deref().unwrap().contains("unavailable"));
        select(&mut modal, 3);
        assert_eq!(modal.selected, 0);
        let page = text(&mut modal).join("\n");
        assert!(page.contains("2 instances") && page.contains("[capacity.plan]"));
        select(&mut modal, 0);
        assert!(matches!(modal.mode, Mode::Instances));
        select(&mut modal, 0);
        select_row(&mut modal, MainRow::Memory);
        select(&mut modal, 1);
        assert!(text(&mut modal).join("\n").contains("SSD-backed"));
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Stay);
        assert!(matches!(modal.mode, Mode::Memory));
        assert!(modal.draft == host.initial);
        assert!(host.session.saved.lock().unwrap().is_empty());
        assert!(host.session.probed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn checking_saved_rows_from_settings_keeps_the_plan_and_requires_confirmation() {
        let (host, mut modal) = fixed_modal(true, Some(3));
        assert!(option(&modal, MainRow::Probe).contains("Check saved plan"));
        select_row(&mut modal, MainRow::Probe);
        assert_eq!(modal.selected, 0);
        let page = text(&mut modal).join("\n");
        assert!(page.contains("4 concurrent requests at 131,072 tokens each"));
        assert!(page.contains("Apply and probe"));
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Stay);
        assert!(!modal.pending());
        assert!(modal.draft == host.initial);
        select_row(&mut modal, MainRow::Probe);
        select(&mut modal, 0);
        assert!(!modal.pending());
        select_row(&mut modal, MainRow::Probe);
        select(&mut modal, 1);
        assert!(modal.pending());
        assert!(plan_save(&mut modal).await.close);
        assert!(matches!(
            host.session.probed.lock().unwrap().as_slice(),
            [None]
        ));
        assert!(host.session.saved.lock().unwrap().is_empty());
        assert!(modal.draft == host.initial);
    }

    #[test]
    fn saved_rows_still_offer_the_general_probe_and_require_a_clean_editor() {
        let (_, mut modal) = fixed_modal(false, None);
        modal.draft.auto_update = !modal.draft.auto_update;
        select_row(&mut modal, MainRow::Probe);
        assert!(modal.error.as_deref().unwrap().contains("Save or discard"));
        assert!(matches!(modal.mode, Mode::Main));
        modal.draft = modal.original.clone();
        select_row(&mut modal, MainRow::Probe);
        modal.key(key(KeyCode::Down));
        modal.key(key(KeyCode::Down));
        assert_eq!(modal.key(key(KeyCode::Enter)), Effect::Probe);
    }

    async fn plan_save(modal: &mut Modal) -> Outcome {
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let Some(outcome) = modal.take_outcome() {
                    return outcome;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn automatic_copies_and_ssd_require_a_separate_plan_decision() {
        for (row, index, limit, probe) in [
            (MainRow::Instances, 1, None, false),
            (MainRow::Instances, 2, Some(2), false),
            (MainRow::Memory, 1, Some(2), true),
        ] {
            let (host, mut modal) = fixed_modal(false, limit);
            select_row(&mut modal, row);
            select(&mut modal, index);
            assert!(matches!(modal.mode, Mode::ReplaceRows(_)));
            assert_eq!(modal.selected, 0);
            assert!(!modal.pending());
            select(&mut modal, if probe { 2 } else { 1 });
            assert!(modal.pending());
            assert!(plan_save(&mut modal).await.close);
            assert!(modal.draft == host.initial);
            let sent = if probe {
                &host.session.probed
            } else {
                &host.session.saved
            };
            let sent = sent.lock().unwrap();
            let [Some(edit)] = sent.as_slice() else {
                panic!("expected one save");
            };
            assert!(edit.fixed_rows.unwrap().remove);
            let mac = edit.managed_omlx.unwrap();
            assert_eq!(mac.automatic, index == 1);
            assert_eq!(mac.instances.get(), 1);
            assert_eq!(mac.memory == MemoryMode::SsdPle, row == MainRow::Memory);
        }
    }

    #[tokio::test]
    async fn a_failed_replacement_does_not_remove_the_plan_on_the_next_save() {
        let (mut host, _) = fixed_modal(true, Some(3));
        host.session = fixture(true).0.session;
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let mut modal = Modal::open(&host, &paths, None).unwrap();
        select_row(&mut modal, MainRow::Instances);
        select(&mut modal, 3);
        select(&mut modal, 1);
        assert!(!plan_save(&mut modal).await.close);
        assert!(modal.error.as_deref().unwrap().contains("Choose the plan"));
        select_row(&mut modal, MainRow::AutoUpdate);
        select_row(&mut modal, MainRow::Save);
        assert!(!plan_save(&mut modal).await.close);
        let saved = host.session.saved.lock().unwrap();
        let [Some(first), Some(second)] = saved.as_slice() else {
            panic!("expected two attempted saves");
        };
        assert!(first.fixed_rows.unwrap().remove);
        assert_eq!(first.managed_omlx.unwrap().instances.get(), 2);
        assert_eq!(second.fixed_rows, host.initial.fixed_rows);
        assert!(second.managed_omlx == host.initial.managed_omlx);
        assert_ne!(second.auto_update, host.initial.auto_update);
    }

    #[tokio::test]
    async fn a_partial_save_only_suggests_retrying_the_same_saved_plan() {
        struct Partial(Draft);

        impl Session for Partial {
            fn validate(&self, _: &Draft) -> Result<(), String> {
                Ok(())
            }

            fn save(self: Arc<Self>, draft: Option<Draft>) -> SaveFuture {
                Box::pin(async move {
                    assert!(draft.unwrap().fixed_rows.unwrap().remove);
                    Ok(Applied {
                        message: "Application pending.".into(),
                        profile: None,
                        retry: Some(self.0.clone()),
                    })
                })
            }
        }

        for count in [None, Some(2), Some(4)] {
            let (_, mut modal) = fixed_modal(true, Some(3));
            let mut saved = modal.original.clone();
            saved.fixed_rows = count.map(|requests| FixedRows {
                requests,
                window_tokens: 131_072,
                remove: false,
            });
            modal.session = Arc::new(Partial(saved.clone()));
            select_row(&mut modal, MainRow::Instances);
            select(&mut modal, 1);
            select(&mut modal, 1);
            let outcome = plan_save(&mut modal).await;
            assert!(!outcome.close);
            assert_eq!(
                outcome.message.contains("Choose the plan"),
                count == Some(4)
            );
            assert_eq!(modal.draft.fixed_rows, saved.fixed_rows);
        }
    }

    #[tokio::test]
    async fn automatic_without_a_saved_plan_keeps_the_ordinary_retry_message() {
        let (mut host, _) = measured_modal();
        host.initial.managed_omlx.as_mut().unwrap().automatic = false;
        host.instance_report.as_mut().unwrap().measured = 1;
        host.session = fixture(true).0.session;
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let mut modal = Modal::open(&host, &paths, None).unwrap();
        select_row(&mut modal, MainRow::Instances);
        select(&mut modal, 0);
        assert!(matches!(modal.mode, Mode::InstanceChange(_)));
        select(&mut modal, 0);
        let outcome = plan_save(&mut modal).await;
        assert!(!outcome.close);
        assert_eq!(outcome.message, "Settings changed elsewhere.");
        assert!(modal.draft.fixed_rows.is_none());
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
                     until it is measured again (about 8 minutes, limit 15 minutes or 45 \
                     on a slow retry)."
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
            os_reserve_percent: 25,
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
            os_reserve_percent: 25,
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
                     recommended 2 (about 8 minutes, limit 15 minutes or 45 \
                     on a slow retry)."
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
            "Separate model instances: Automatic (up to 2, RAM limit 3)"
        );
        select(&mut modal, 1);
        assert_eq!(modal.instance_options(), ["Automatic", "1", "2", "3"]);
        assert_eq!(modal.selected, 0);
        select(&mut modal, 0);
        assert!(modal.draft == host.initial);
        select(&mut modal, 1);
        select(&mut modal, 3);
        let managed = modal.draft.managed_omlx.unwrap();
        assert_eq!((managed.instances.get(), managed.automatic), (3, false));
        assert!(matches!(modal.mode, Mode::Main));
        select_row(&mut modal, MainRow::Instances);
        assert_eq!(modal.selected, 3);
        select(&mut modal, 0);
        assert!(modal.draft.managed_omlx.unwrap().automatic);
    }

    #[tokio::test]
    async fn retrying_a_partial_save_keeps_permissions_narrowed_in_another_terminal() {
        struct Partial {
            saved: Draft,
            requests: Mutex<Vec<Draft>>,
        }

        impl Session for Partial {
            fn validate(&self, _: &Draft) -> Result<(), String> {
                Ok(())
            }

            fn save(self: Arc<Self>, draft: Option<Draft>) -> SaveFuture {
                Box::pin(async move {
                    let mut requests = self.requests.lock().unwrap();
                    requests.push(draft.expect("pending edits"));
                    let retry = requests.len() < 3;
                    Ok(Applied {
                        message: if retry {
                            "Model unavailable."
                        } else {
                            "Saved."
                        }
                        .into(),
                        profile: None,
                        retry: retry.then(|| self.saved.clone()),
                    })
                })
            }
        }

        let (_, mut modal) = fixture(false);
        let mut saved = modal.original.clone();
        saved.auto_update = !saved.auto_update;
        saved.agents.permissions = quip_types::AgentPermissions::RESEARCH;
        saved.agents.encourage_side_agents = false;
        saved.agents.job_reminder_minutes = 0;
        saved.system_prompt = "Updated from another terminal".into();
        saved.context.reconstruction_tokens = Some(10_000);
        saved.context.recent_tool_tokens = Some(2_000);
        let host = Arc::new(Partial {
            saved,
            requests: Mutex::new(Vec::new()),
        });
        modal.session = host.clone();
        modal.draft.auto_update = host.saved.auto_update;
        modal.draft.model_alias = Some("qwen4-standard".into());
        modal.draft.context.recent_tool_tokens = Some(3_000);
        for finished in [false, false, true] {
            select_row(&mut modal, MainRow::Save);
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
            assert_eq!(outcome.close, finished);
        }
        let requests = host.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[0].agents.permissions,
            quip_types::AgentPermissions::FULL
        );
        assert_eq!(
            requests[1].agents.permissions,
            quip_types::AgentPermissions::RESEARCH
        );
        assert!(!requests[1].agents.encourage_side_agents);
        assert_eq!(requests[1].agents.job_reminder_minutes, 0);
        assert_eq!(requests[1].system_prompt, host.saved.system_prompt);
        assert_eq!(requests[1].context.reconstruction_tokens, Some(10_000));
        assert_eq!(requests[1].context.recent_tool_tokens, Some(3_000));
        assert_eq!(requests[1].auto_update, host.saved.auto_update);
        assert_eq!(requests[1].model_alias.as_deref(), Some("qwen4-standard"));
        assert!(modal.draft == requests[1] && requests[1] == requests[2]);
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
        modal.draft.appearance.collapse.reads = false;
        modal.draft.model_alias = Some("qwen4-standard".into());
        select_row(&mut modal, MainRow::Save);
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
        assert_eq!(outcome.appearance, Some(modal.draft.appearance.clone()));
        assert_eq!(modal.error.as_deref(), Some(outcome.message.as_str()));
        assert_eq!(modal.original.agents, modal.draft.agents);
        assert_eq!(modal.original.appearance, modal.draft.appearance);
        assert_eq!(modal.changed_appearance(), None);
        // Only the model is left to save or discard.
        assert_eq!(option(&modal, MainRow::Save), "Save and apply changes");
        assert_eq!(option(&modal, MainRow::Close), "Discard changes and close");
        modal.draft.model_alias = modal.original.model_alias.clone();
        assert_eq!(option(&modal, MainRow::Close), "Close");
    }

    #[tokio::test]
    async fn outcome_distinguishes_a_saved_draft_from_a_conflict() {
        for fail in [false, true] {
            let (host, mut modal) = fixture(fail);
            modal.draft.codex_skills = false;
            select_row(&mut modal, MainRow::Save);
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
            // Only "Apply saved settings / reload resources", which saves no
            // draft, reloads.
            assert!(!outcome.reload);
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

    #[tokio::test]
    async fn applying_the_saved_settings_sends_no_draft_and_asks_for_a_reload() {
        for fail in [false, true] {
            let (host, mut modal) = fixture(fail);
            assert_eq!(
                option(&modal, MainRow::Save),
                "Apply saved settings / reload resources"
            );
            select_row(&mut modal, MainRow::Save);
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

            // A refused apply keeps the panel open and reloads nothing.
            assert_eq!(outcome.close, !fail);
            assert_eq!(outcome.reload, !fail);
            let saved = host.session.saved.lock().unwrap();
            assert_eq!(saved.len(), 1);
            assert!(saved[0].is_none());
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
                     262,144 until it is measured (about 8 minutes, limit 15 minutes or 45 \
                     on a slow retry)."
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
        host.initial
            .managed_omlx
            .as_mut()
            .unwrap()
            .os_reserve_percent = 0;
        host.overview.backend.mode = BackendMode::ManagedLlamaCpp;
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
            option(&modal, MainRow::OsReserve),
            "Memory for the OS and other apps: 0% of each GPU’s VRAM"
        );
        assert_eq!(
            option(&modal, MainRow::Instances),
            "Separate model instances: Automatic"
        );
        select_row(&mut modal, MainRow::OsReserve);
        modal.paste("8");
        modal.key(key(KeyCode::Enter));
        assert_eq!(modal.draft.managed_omlx.unwrap().os_reserve_percent, 8);
        select_row(&mut modal, MainRow::OsReserve);
        modal.paste("0");
        modal.key(key(KeyCode::Enter));
        assert_eq!(modal.draft.managed_omlx.unwrap().os_reserve_percent, 0);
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

    /// A daemon on a 32,768-token window with a configured 65,536-token
    /// reserve, which the window clamps to a quarter of itself.
    pub(super) fn small_window() -> DisplayProfile {
        DisplayProfile {
            model: "local-qwen4".into(),
            thinking: "high".into(),
            context_tokens: 32_768,
            automatic_compaction: true,
            context_policy: Some(ContextPolicyView {
                automatic: true,
                trigger_tokens: 24_576,
                reserve: ContextBudget {
                    tokens: 8_192,
                    configured: Some(65_536),
                    clamp: Some(ContextClamp::Backend),
                },
                keep_recent: ContextBudget {
                    tokens: 2_048,
                    configured: None,
                    clamp: None,
                },
                reconstruction: Some(ContextBudget {
                    tokens: 4_096,
                    configured: None,
                    clamp: None,
                }),
                recent_tools: Some(ContextBudget {
                    tokens: 4_096,
                    configured: None,
                    clamp: None,
                }),
                fixed_tokens: Some(9_000),
                fixed_counted: true,
            }),
        }
    }

    fn with_profile(profile: DisplayProfile) -> Modal {
        let (host, _) = fixture(false);
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let mut modal = Modal::open(&host, &paths, Some(&profile)).unwrap();
        modal.original.context.reserve_tokens = Some(65_536);
        modal.draft.context.reserve_tokens = Some(65_536);
        modal
    }

    /// Settings-coverage §4.1: the rows in order, with the rows other designs
    /// add left to them.
    #[test]
    fn the_main_page_lists_every_setting_in_order() {
        let (mut host, _) = fixture(false);
        host.overview = Overview {
            backend: Backend {
                mode: BackendMode::ExternalQwen,
                ..Backend::default()
            },
            mcp_servers: vec![
                Configured {
                    name: "files".into(),
                    transport: Some("stdio"),
                    enabled: true,
                },
                Configured {
                    name: "search".into(),
                    transport: Some("http"),
                    enabled: false,
                },
            ],
        };
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let modal = Modal::open(&host, &paths, None).unwrap();
        assert_eq!(
            modal.main_options(),
            [
                "External model: local-qwen4",
                "Separate model instances: external backend",
                "Unload after idle: external backend",
                "Inference backend: External Qwen",
                "Lightpanda: not configured",
                "System prompt additions: 8 characters",
                "[✔]  Skill discovery",
                "[✔]  Codex skills",
                "[✔]  Claude skills",
                "[✔]  Claude plugin skills",
                "[✔]  User skills",
                "[✔]  Project skills",
                "[✔]  Built-in skills",
                "Additional skill directories: 0",
                "Disabled skills: 0",
                "Context policy: automatic compaction",
                "Default thinking: backend default",
                "Thinking per model: none",
                "[✔]  Resume goals after restart",
                "Appearance",
                "Terminal interface",
                "Agent permissions and coordination",
                "MCP servers: 1 of 2 enabled",
                "[✔]  Gent MCP",
                "Extensions: 0 of 0 enabled",
                "[ ]  Automatic Quip updates",
                "[ ]  Automatic model retry",
                "Apply saved settings / reload resources",
                "Close",
            ]
        );
    }

    #[test]
    fn local_reasoning_limits_validate_before_changing_the_draft() {
        let mut modal = with_profile(small_window());
        select_row(&mut modal, MainRow::Context);
        let edit = |modal: &mut Modal, value: &str| {
            modal.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
            modal.paste(value);
            modal.key(key(KeyCode::Enter));
        };
        select(&mut modal, 6);
        edit(&mut modal, "100");
        assert!(modal.error.as_deref().unwrap().contains("budget_percent"));
        assert_eq!(modal.draft.reasoning.budget_percent, 75);
        edit(&mut modal, "0");
        assert!(matches!(modal.mode, Mode::Context));
        assert_eq!(
            modal.context_page().options[6],
            "Local Qwen thinking budget: unlimited"
        );
        modal.key(key(KeyCode::Down));
        modal.key(key(KeyCode::Char(' ')));
        assert!(!modal.draft.reasoning.loop_guard);
        select(&mut modal, 8);
        edit(&mut modal, "4095");
        assert!(
            modal
                .error
                .as_deref()
                .unwrap()
                .contains("loop_window_bytes")
        );
        edit(&mut modal, "4096");
        assert_eq!(modal.draft.reasoning.loop_window_bytes, 4096);
        select(&mut modal, 8);
        edit(&mut modal, "");
        assert_eq!(modal.draft.reasoning.loop_window_bytes, 8192);
        assert!(modal.original.reasoning.is_default());
    }

    #[test]
    fn the_context_page_edits_the_draft_beside_the_daemons_values() {
        let mut modal = with_profile(small_window());
        select_row(&mut modal, MainRow::Context);
        let text = screen(&mut modal, 100, 40);
        assert_eq!(text[1], " Context policy");
        assert_eq!(
            text[2],
            " Effective limit 32,768 tokens · compaction starts at 24,576"
        );
        assert_eq!(text[3], " System prompt and tools: 9,000 tokens (counted)");
        assert_eq!(
            modal.context_page().options,
            [
                "[✔]  Automatic compaction",
                "[ ]  Block images",
                "Reserve tokens: 65,536 (clamped to 8,192 for this backend)",
                "Recent tail tokens: auto (2,048)",
                "Reconstruction target (tokens): auto (4,096)",
                "Recent tool tokens: auto (4,096)",
                "Local Qwen thinking budget: 75% of output",
                "[✔]  llama.cpp loop guard",
                "llama.cpp loop window: 8,192 bytes",
                "Back to settings",
            ]
        );

        // Space changes automatic compaction, which saves at once and so
        // is never an unsaved change of the draft.
        assert_eq!(
            modal.key(key(KeyCode::Char(' '))),
            Effect::Change {
                setting: Setting::AutoCompact,
                previous: "true".into(),
            }
        );
        assert_eq!(modal.context_page().options[0], "[ ]  Automatic compaction");
        assert_eq!(
            screen(&mut modal, 100, 40)[2],
            " Effective limit 32,768 tokens · automatic compaction off"
        );
        assert!(!modal.draft.context.auto_compaction);
        assert!(!modal.original.context.auto_compaction);
        // Block images too.
        modal.key(key(KeyCode::Down));
        assert_eq!(
            modal.key(key(KeyCode::Enter)),
            Effect::Change {
                setting: Setting::BlockImages,
                previous: "false".into(),
            }
        );
        assert_eq!(modal.context_page().options[1], "[✔]  Block images");

        // The reserve edits as a number; empty restores automatic sizing.
        select(&mut modal, 2);
        let text = screen(&mut modal, 100, 40);
        assert_eq!(
            text[1],
            " Tokens kept free for the reply and compaction (empty restores auto)"
        );
        assert_eq!(text[3], "> 65536");
        assert_eq!(text[5], " enter submit  escape/ctrl+c cancel");
        for invalid in ["0", "16777217", "1,000", "-5"] {
            modal.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
            modal.paste(invalid);
            modal.key(key(KeyCode::Enter));
            assert_eq!(
                modal.error.as_deref(),
                Some("Enter a whole number from 1 to 16,777,216, or leave empty for auto."),
                "{invalid}"
            );
            assert_eq!(modal.draft.context.reserve_tokens, Some(65_536));
        }
        modal.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        modal.key(key(KeyCode::Enter));
        assert!(matches!(modal.mode, Mode::Context));
        assert_eq!(modal.selected, 2);
        assert_eq!(modal.draft.context.reserve_tokens, None);
        // The daemon's numbers describe the saved reserve, not this one.
        assert_eq!(modal.context_page().options[2], "Reserve tokens: auto");

        select(&mut modal, 3);
        assert_eq!(
            screen(&mut modal, 100, 40)[1],
            " Recent tokens kept verbatim when compacting (empty restores auto)"
        );
        modal.paste("16777216");
        modal.key(key(KeyCode::Enter));
        assert_eq!(modal.selected, 3);
        assert_eq!(modal.draft.context.keep_recent_tokens, Some(16_777_216));
        assert_eq!(
            modal.context_page().options[3],
            "Recent tail tokens: 16,777,216"
        );

        modal.key(key(KeyCode::Esc));
        assert!(matches!(modal.mode, Mode::Main));
        assert_eq!(modal.selected, modal.main_index(MainRow::Context));
        assert_eq!(
            option(&modal, MainRow::Context),
            "Context policy: compaction off"
        );
    }

    #[test]
    fn reconstruction_and_recent_tool_budgets_edit_and_reset_independently() {
        let mut modal = with_profile(small_window());
        select_row(&mut modal, MainRow::Context);
        for (row, hint, input) in [
            (4, "1/8 of the window", "10000"),
            (5, "last three tool calls", "2500"),
        ] {
            select(&mut modal, row);
            assert!(screen(&mut modal, 100, 40)[1].contains(hint));
            modal.paste("0");
            modal.key(key(KeyCode::Enter));
            assert!(modal.error.as_deref().unwrap().contains("16,777,216"));
            modal.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
            modal.paste(input);
            modal.key(key(KeyCode::Enter));
            assert!(matches!(modal.mode, Mode::Context));
            assert_eq!(modal.selected, row);
        }
        assert_eq!(modal.draft.context.reconstruction_tokens, Some(10_000));
        assert_eq!(modal.draft.context.recent_tool_tokens, Some(2_500));
        assert_eq!(
            modal.context_page().options[4..6],
            [
                "Reconstruction target (tokens): 10,000",
                "Recent tool tokens: 2,500"
            ]
        );
        for row in [4, 5] {
            select(&mut modal, row);
            modal.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
            modal.key(key(KeyCode::Enter));
            assert!(modal.context_page().options[row].contains("auto"));
        }
        assert_eq!(modal.draft.context, modal.original.context);
    }

    #[test]
    fn the_context_page_names_each_clamp_and_a_daemon_without_one() {
        let mut profile = small_window();
        let policy = profile.context_policy.as_mut().unwrap();
        policy.automatic = false;
        policy.fixed_counted = false;
        policy.reserve = ContextBudget {
            tokens: 4_096,
            configured: Some(65_536),
            clamp: Some(ContextClamp::SystemPrompt),
        };
        let mut modal = with_profile(profile.clone());
        select_row(&mut modal, MainRow::Context);
        modal.key(key(KeyCode::Char(' ')));
        let page = modal.context_page();
        assert_eq!(
            page.context,
            [
                "Effective limit 32,768 tokens · automatic compaction off",
                "System prompt and tools: 9,000 tokens (estimated)",
            ]
        );
        assert_eq!(
            page.options[2],
            "Reserve tokens: 65,536 (clamped to 4,096 to fit the system prompt)"
        );
        profile.context_policy.as_mut().unwrap().reserve.clamp = Some(ContextClamp::Unknown);
        assert_eq!(
            with_profile(profile.clone()).context_page().options[2],
            "Reserve tokens: 65,536 (clamped to 4,096)"
        );

        // Older daemons report the reserve and tail only.
        let policy = profile.context_policy.as_mut().unwrap();
        policy.reconstruction = None;
        policy.recent_tools = None;
        assert_eq!(
            with_profile(profile.clone()).context_page().options[4..6],
            [
                "Reconstruction target (tokens): auto",
                "Recent tool tokens: auto"
            ]
        );

        // A daemon from before the context policy reports only its limit.
        profile.context_policy = None;
        let page = with_profile(profile).context_page();
        assert_eq!(page.context, ["Effective limit 32,768 tokens"]);
        assert_eq!(
            page.options[2..4],
            ["Reserve tokens: 65,536", "Recent tail tokens: auto"]
        );
        // Without a daemon there is nothing to report.
        let (_, modal) = fixture(false);
        assert!(modal.context_page().context.is_empty());
    }

    #[test]
    fn the_default_thinking_list_marks_the_draft_level() {
        let (_, mut modal) = fixture(false);
        select_row(&mut modal, MainRow::Thinking);
        let text = screen(&mut modal, 100, 40);
        assert_eq!(text[1], " Default thinking level for new chats");
        assert_eq!(
            modal.thinking_page().options,
            [
                "off: No reasoning",
                "low: Light reasoning",
                "high: Deep reasoning",
                "xhigh: Extra-high reasoning",
                "Use backend default (current)",
            ]
        );
        assert_eq!(modal.selected, 4);
        select(&mut modal, 3);
        assert!(matches!(modal.mode, Mode::Main));
        assert_eq!(modal.selected, modal.main_index(MainRow::Thinking));
        assert_eq!(modal.draft.thinking_default, Some(ThinkingLevel::Xhigh));
        assert_eq!(option(&modal, MainRow::Thinking), "Default thinking: xhigh");

        // A level only upstream has, such as an imported one, shows in the upstream order.
        modal.draft.thinking_default = Some(ThinkingLevel::Medium);
        select_row(&mut modal, MainRow::Thinking);
        assert_eq!(
            modal.thinking_page().options[2..4],
            [
                "medium (current): Each model uses the nearest level it offers",
                "high: Deep reasoning",
            ]
        );
        assert_eq!(modal.selected, 2);
        select(&mut modal, 5);
        assert_eq!(modal.draft.thinking_default, None);
        assert_eq!(
            option(&modal, MainRow::Thinking),
            "Default thinking: backend default"
        );
        // Escape leaves the draft as it was.
        select_row(&mut modal, MainRow::Thinking);
        modal.key(key(KeyCode::Up));
        modal.key(key(KeyCode::Esc));
        assert_eq!(modal.draft.thinking_default, None);
    }

    /// Without a saved default the row names the backend's default level,
    /// which the chat's model state reports, as a budget shows `auto (N)`.
    #[test]
    fn the_default_thinking_row_names_the_backends_level() {
        let (_, mut modal) = fixture(false);
        let mut state = crate::app::tests::model_state(&crate::app::tests::attached());
        state.thinking_default = Some("high".into());
        modal.follow_chat(Some(&state));
        assert_eq!(
            option(&modal, MainRow::Thinking),
            "Default thinking: backend default (high)"
        );
        // The list keeps the design's wording.
        select_row(&mut modal, MainRow::Thinking);
        assert_eq!(
            modal.thinking_page().options.last().unwrap(),
            "Use backend default (current)"
        );
        // A level in the draft replaces it.
        select(&mut modal, 1);
        assert_eq!(option(&modal, MainRow::Thinking), "Default thinking: low");

        // With a saved default the state reports that one, so a draft that
        // drops it does not know the backend's level.
        modal.original.thinking_default = Some(ThinkingLevel::Low);
        state.thinking_default = Some("low".into());
        modal.follow_chat(Some(&state));
        modal.draft.thinking_default = None;
        assert_eq!(
            option(&modal, MainRow::Thinking),
            "Default thinking: backend default"
        );
        // Nor does a daemon that reports no level or text that names none.
        modal.original.thinking_default = None;
        for reported in [None, Some("\u{1b}[2Jhigh")] {
            state.thinking_default = reported.map(Into::into);
            modal.follow_chat(Some(&state));
            assert_eq!(
                option(&modal, MainRow::Thinking),
                "Default thinking: backend default"
            );
        }
        state.thinking_default = Some("high".into());
        modal.follow_chat(Some(&state));
        modal.follow_chat(None);
        assert_eq!(
            option(&modal, MainRow::Thinking),
            "Default thinking: backend default"
        );
    }

    /// `/settings` reads the attached chat's model state.
    #[tokio::test]
    async fn settings_opened_in_a_chat_show_its_backend_level() {
        let mut app = crate::app::tests::attached();
        let state = crate::app::tests::model_state(&app);
        crate::app::tests::chat_model_update(&mut app, &state, None);
        let (host, _) = fixture(false);
        app.paths = Some(RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap());
        app.settings_source = Some(Arc::new(host));
        app.open_settings();
        let modal = app.settings.as_ref().expect("/settings opens a panel");
        assert_eq!(
            option(modal, MainRow::Thinking),
            "Default thinking: backend default (high)"
        );
    }

    #[test]
    fn resume_goals_toggles_in_the_draft() {
        let (host, mut modal) = fixture(false);
        select_row(&mut modal, MainRow::ResumeGoals);
        assert!(!modal.draft.goals.resume_after_restart);
        assert_eq!(
            option(&modal, MainRow::ResumeGoals),
            "[ ]  Resume goals after restart"
        );
        assert_eq!(
            screen(&mut modal, 100, 40)[1],
            " Quip settings (unsaved changes)"
        );
        modal.key(key(KeyCode::Char(' ')));
        assert!(modal.draft.goals.resume_after_restart);
        assert!(host.session.saved.lock().unwrap().is_empty());
    }

    #[test]
    fn read_only_pages_show_the_backend_servers_and_extensions() {
        let (mut host, _) = fixture(false);
        host.overview = Overview {
            backend: Backend {
                mode: BackendMode::ExternalQwen,
                model: Some("local-qwen4".into()),
                endpoint: Some("http://127.0.0.1:8000/v1/chat/completions".into()),
                context_tokens: Some(32_768),
                output_tokens: Some(2_048),
            },
            mcp_servers: vec![
                Configured {
                    name: "files".into(),
                    transport: Some("stdio"),
                    enabled: true,
                },
                Configured {
                    name: "search\u{1b}[2J".into(),
                    transport: Some("http"),
                    enabled: false,
                },
            ],
        };
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let mut modal = Modal::open(&host, &paths, Some(&small_window())).unwrap();
        select_row(&mut modal, MainRow::Backend);
        assert_eq!(
            screen(&mut modal, 100, 40)[1..12],
            [
                " Inference backend",
                " Mode: External Qwen",
                " Model: local-qwen4",
                " Endpoint: http://127.0.0.1:8000/v1/chat/completions",
                " Configured context: 32,768 tokens, output 2,048 tokens",
                " Effective ceiling: 32,768 tokens",
                " System prompt and tools: 9,000 tokens (counted)",
                " Change the backend with quip setup.",
                "",
                " ▸ Back to settings",
                "",
            ]
        );
        // The chat's model state says why the ceiling has its value.
        let mut state = crate::app::tests::model_state(&crate::app::tests::attached());
        state.context_limit = 32_768;
        modal.live.ceiling = None;
        modal.follow_chat(Some(&state));
        assert!(
            modal.info_page(info::Page::Backend).context.contains(
                &"Effective ceiling: 32,768 tokens (configured backend limit)".to_owned()
            )
        );
        assert_eq!(modal.key(key(KeyCode::Enter)), Effect::Stay);
        assert!(matches!(modal.mode, Mode::Main));
        assert_eq!(modal.selected, modal.main_index(MainRow::Backend));

        select_row(&mut modal, MainRow::McpServers);
        let text = screen(&mut modal, 100, 40);
        assert_eq!(text[1], " MCP servers");
        assert_eq!(text[3], " ▸ files (stdio) enabled");
        // Names are the user's text: terminal controls are dropped.
        assert_eq!(text[5], "   search (http) disabled");
        assert_eq!(text[7], "   Back to settings");
        assert_eq!(
            text[9],
            " Change servers in [mcp.servers] (quip settings edit)."
        );
        // Enter on any row returns, since nothing here changes.
        assert_eq!(modal.key(key(KeyCode::Enter)), Effect::Stay);
        assert_eq!(modal.selected, modal.main_index(MainRow::McpServers));

        select_row(&mut modal, MainRow::Extensions);
        let text = screen(&mut modal, 100, 40);
        assert_eq!(
            text[1..6],
            [
                " Extensions",
                " No extensions are configured.",
                "",
                " ▸ Back to settings",
                "",
            ]
        );
        assert_eq!(
            text[6],
            " Change extensions in [extensions] (quip settings edit)."
        );
        modal.key(key(KeyCode::Esc));
        assert_eq!(modal.selected, modal.main_index(MainRow::Extensions));
        assert!(modal.draft == host.initial);
    }

    #[test]
    fn a_late_profile_keeps_the_focused_setting_when_matches_move() {
        let (mut host, _) = fixture(false);
        host.initial.model_alias = None;
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let mut modal = Modal::open(&host, &paths, None).unwrap();
        modal.paste("e");
        let original = modal.main_index(MainRow::Extensions);
        modal.selected = original;
        let _ = screen(&mut modal, 100, 34);
        assert!(!modal.hit_rows.is_empty());
        let (sender, receiver) = oneshot::channel();
        modal.live.refresh = Some(receiver);
        assert!(sender.send(Some(small_window())).is_ok());
        assert!(modal.poll_profile());
        assert_ne!(modal.selected, original);
        assert_eq!(modal.main_rows()[modal.selected], MainRow::Extensions);
        assert!(modal.hit_rows.is_empty());
        modal.key(key(KeyCode::Enter));
        assert!(matches!(modal.mode, Mode::Info(info::Page::Extensions)));
    }

    #[test]
    fn a_live_model_overrides_the_saved_journal_only_setting() {
        let (mut host, _) = fixture(false);
        host.initial.model_alias = None;
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let modal = Modal::open(&host, &paths, Some(&small_window())).unwrap();
        assert_eq!(
            modal.main_label(MainRow::Model),
            "External model: local-qwen4"
        );
        assert_eq!(
            modal.main_label(MainRow::Backend),
            "Inference backend: Runtime override"
        );
        let details = modal.info_page(info::Page::Backend).context;
        assert_eq!(
            details[..2],
            ["Saved mode: Journal only", "Running model: local-qwen4"]
        );
        assert!(!details.iter().any(|line| line.contains("without running")));
    }

    #[tokio::test]
    async fn extension_switches_stay_in_the_draft_until_saved() {
        let (mut host, _) = fixture(false);
        host.initial.extensions = [("zulu".into(), true), ("alpha".into(), false)].into();
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let mut modal = Modal::open(&host, &paths, None).unwrap();
        assert_eq!(
            option(&modal, MainRow::Extensions),
            "Extensions: 1 of 2 enabled"
        );
        select_row(&mut modal, MainRow::Extensions);
        let text = screen(&mut modal, 100, 40).join("\n");
        assert!(text.contains("Global extensions"));
        assert!(text.contains("Project trust and launch restrictions"));
        assert_eq!(
            modal.info_page(info::Page::Extensions).options,
            ["[ ]  alpha", "[✔]  zulu", "Back to settings"]
        );
        modal.key(key(KeyCode::Char(' ')));
        assert_eq!(modal.selected, 0);
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Stay);
        assert_eq!(
            option(&modal, MainRow::Extensions),
            "Extensions: 2 of 2 enabled"
        );
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Close);
        assert!(host.session.saved.lock().unwrap().is_empty());

        let mut modal = Modal::open(&host, &paths, None).unwrap();
        select_row(&mut modal, MainRow::Extensions);
        select(&mut modal, 1);
        assert_eq!(modal.selected, 1);
        select(&mut modal, 2);
        assert_eq!(modal.selected, modal.main_index(MainRow::Extensions));
        assert_eq!(
            option(&modal, MainRow::Extensions),
            "Extensions: 0 of 2 enabled"
        );
        assert!(host.session.saved.lock().unwrap().is_empty());
        select_row(&mut modal, MainRow::Save);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while modal.take_outcome().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut expected = host.initial;
        *expected.extensions.get_mut("zulu").unwrap() = false;
        assert!(host.session.saved.lock().unwrap().as_slice() == [Some(expected)]);
    }

    #[test]
    fn a_journal_only_backend_describes_the_saved_mode() {
        let (_, mut modal) = fixture(false);
        select_row(&mut modal, MainRow::Backend);
        assert_eq!(
            modal.info_page(info::Page::Backend).context,
            [
                "Mode: Journal only",
                "This mode records chats without running a model.",
                "Change the backend with quip setup.",
            ]
        );
    }

    /// The per-model row asks the app for the models it lists, and the
    /// Terminal interface row opens its page; neither changes the draft.
    #[test]
    fn the_rows_that_save_at_once_open_their_pages() {
        let (host, mut modal) = fixture(false);
        for _ in 0..modal.main_index(MainRow::ModelThinking) {
            modal.key(key(KeyCode::Down));
        }
        assert_eq!(modal.key(key(KeyCode::Enter)), Effect::OpenLevels);
        assert!(matches!(modal.mode, Mode::Main));
        select_row(&mut modal, MainRow::Interface);
        assert!(matches!(modal.mode, Mode::Interface));
        assert!(modal.draft == host.initial);
        assert!(host.session.saved.lock().unwrap().is_empty());
    }

    struct Answering(Option<DisplayProfile>);

    impl Source for Answering {
        fn open(&self, _paths: &RuntimePaths) -> Result<Snapshot, String> {
            Ok(fixture(false).0.open(_paths).unwrap())
        }

        fn display_profile(&self, _paths: &RuntimePaths) -> ProfileFuture {
            let profile = self.0.clone();
            Box::pin(async move { profile })
        }
    }

    /// The daemon's answer replaces the profile the panel opened with; no
    /// answer keeps it.
    #[tokio::test]
    async fn the_daemons_profile_refreshes_the_context_page() {
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        let mut stale = small_window();
        stale.context_tokens = 1_048_576;
        stale.model = "earlier-model".into();
        for answer in [Some(small_window()), None] {
            let source = Answering(answer.clone());
            let mut modal = Modal::open(&source, &paths, Some(&stale)).unwrap();
            modal.follow_daemon(None, source.display_profile(&paths));
            assert!(modal.refreshing());
            let changed = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                loop {
                    let changed = modal.progress_changed();
                    if !modal.refreshing() {
                        break changed;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(changed, answer.is_some());
            let current = answer.as_ref().unwrap_or(&stale);
            assert_eq!(modal.running_model(), Some(current.model.as_str()));
            assert_eq!(
                modal.main_label(MainRow::Model),
                if answer.is_some() {
                    "External model: local-qwen4"
                } else {
                    "External model: local-qwen4 (running: earlier-model)"
                }
            );
            let limit = if answer.is_some() {
                "32,768"
            } else {
                "1,048,576"
            };
            assert!(
                modal.context_page().context[0].starts_with(&format!("Effective limit {limit}")),
                "{:?}",
                modal.context_page().context
            );
        }
    }

    /// A chat deleted in another client while the panel waits only for the
    /// daemon's profile closes the panel, which nothing would close over
    /// the picker. A save in flight keeps it until the save finishes.
    #[tokio::test]
    async fn a_deleted_chat_closes_a_panel_that_waits_only_for_the_daemon() {
        let (actions, _) = tokio::sync::mpsc::channel(4);
        for saving in [false, true] {
            let mut app = crate::app::tests::attached();
            let mut modal = test_modal();
            modal.follow_daemon(None, Box::pin(std::future::pending()));
            if saving {
                modal.draft.codex_skills = false;
                select_row(&mut modal, MainRow::Save);
            }
            app.settings = Some(modal);
            // The refresh still keeps the panel drawing until it arrives.
            assert!(app.settings_pending());
            let mut session = app.session.clone().unwrap();
            session.archived = true;
            session.metadata_revision += 1;
            app.update(crate::network::Update::Session(session));
            assert!(app.session.is_none());
            assert_eq!(app.settings.is_some(), saving);
            if saving {
                tokio::time::timeout(std::time::Duration::from_secs(1), async {
                    while app.settings.is_some() {
                        app.poll_settings(&actions);
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
            }
            // The next poll reads the saved agent permissions, which a
            // save or another client may have changed.
            app.poll_settings(&actions);
            assert!(!app.settings_pending());
        }
    }
}
