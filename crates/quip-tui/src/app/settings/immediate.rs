//! The `/settings` rows that save at once share one ordered queue.
//! Local edits apply in this terminal and Ctrl+T uses the same queue.
//! Connect edits the host defaults and keeps this terminal's preferences.

use super::super::{Action, App};
use crate::{
    TerminalMode, TuiError,
    keymap::{Action as KeyAction, Keymap},
    settings::{PreferenceRefusal, Preferences},
    terminal::TerminalGuard,
    transcript::safe_text,
};
use quip_types::{
    ChatModelChange, DefaultProjectTrust, DoubleEscapeAction, QueueMode, QuietStartup,
    ReasoningLevel, SessionId, ThinkingLevel, TreeFilterMode, TuiMode,
};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};

pub(super) const CHANGED_ELSEWHERE: &str = "Settings changed elsewhere. Reopen /settings.";
/// How long quitting waits for the saves not finished yet.
const EXIT_WAIT: Duration = Duration::from_secs(5);
pub(super) const OVERLAYS_OPEN: &str = "Close active overlays before changing TUI mode";

/// A setting that saves at once. The per-model thinking levels save at
/// once too, as [`Target::Level`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::app) enum Setting {
    AutoCompact,
    BlockImages,
    HideThinking,
    ShowImages,
    ImageWidth,
    SkillCommands,
    EditorPadding,
    AutocompleteMaxVisible,
    SteeringMode,
    FollowUpMode,
    QuietStartup,
    /// `default_project_trust`, which the daemon reads at each trust
    /// check rather than this terminal.
    DefaultProjectTrust,
    DoubleEscapeAction,
    TreeFilterMode,
    TuiMode,
    CopyOnSelect,
}

/// The terminal features and shortcuts when the panel opened.
#[derive(Default)]
pub(super) struct Interface {
    images: bool,
    show_thinking: String,
    steering: String,
    follow_up: String,
    copy: String,
}

impl Interface {
    fn new(images: bool, keys: &Keymap) -> Self {
        const DELIVERY: &str =
            "'one-at-a-time': deliver one, wait for response. 'all': deliver all at once.";
        let thinking = keys.display(KeyAction::AppThinkingToggle);
        let submit = keys.display(KeyAction::TuiInputSubmit);
        let follow_up = keys.display(KeyAction::AppMessageFollowUp);
        let copy = keys.display(KeyAction::AppMessageCopy);
        Self {
            images,
            show_thinking: if thinking.is_empty() {
                "Saves at once. No thinking shortcut is bound.".into()
            } else {
                format!("Saves at once. {thinking} switches it too.")
            },
            steering: if submit.is_empty() {
                format!("No submit shortcut is bound. {DELIVERY}")
            } else {
                format!("{submit} while streaming queues steering messages. {DELIVERY}")
            },
            follow_up: if follow_up.is_empty() {
                format!("No follow-up shortcut is bound. {DELIVERY}")
            } else {
                format!("{follow_up} queues follow-up messages until agent stops. {DELIVERY}")
            },
            copy: if copy.is_empty() {
                "Automatically copy selected text in fullscreen mode. No copy shortcut is bound."
                    .into()
            } else {
                format!(
                    "Automatically copy selected text in fullscreen mode. When off, copy transcript selections with {copy}"
                )
            },
        }
    }

    /// Keep both display controls while images are hidden so the user can
    /// turn them on again. Only lack of a protocol hides the controls.
    pub(super) fn rows(&self) -> impl Iterator<Item = Setting> {
        Setting::ALL.into_iter().filter(|row| match row {
            Setting::AutoCompact | Setting::BlockImages | Setting::HideThinking => false,
            Setting::ShowImages | Setting::ImageWidth => self.images,
            _ => true,
        })
    }
}

impl Setting {
    const ALL: [Self; 16] = [
        Self::AutoCompact,
        Self::BlockImages,
        Self::HideThinking,
        Self::ShowImages,
        Self::ImageWidth,
        Self::SkillCommands,
        Self::EditorPadding,
        Self::AutocompleteMaxVisible,
        Self::SteeringMode,
        Self::FollowUpMode,
        Self::QuietStartup,
        Self::DefaultProjectTrust,
        Self::DoubleEscapeAction,
        Self::TreeFilterMode,
        Self::TuiMode,
        Self::CopyOnSelect,
    ];

    fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|setting| *setting == self)
            .unwrap_or_default()
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::AutoCompact => "Automatic compaction",
            Self::BlockImages => "Block images",
            Self::HideThinking => "Show thinking",
            Self::ShowImages => "Show images",
            Self::ImageWidth => "Image width",
            Self::SkillCommands => "Skill commands",
            Self::SteeringMode => "Steering mode",
            Self::FollowUpMode => "Follow-up mode",
            Self::CopyOnSelect => "Fullscreen copy on select",
            Self::EditorPadding => "Editor padding",
            Self::AutocompleteMaxVisible => "Autocomplete rows",
            Self::QuietStartup => "Quiet startup",
            Self::DefaultProjectTrust => "Default project trust",
            Self::DoubleEscapeAction => "Double Escape",
            Self::TreeFilterMode => "Tree filter",
            Self::TuiMode => "TUI mode",
        }
    }

    /// What the row does, shown under the page while the row is selected.
    pub(super) fn description(self, interface: &Interface) -> &str {
        match self {
            Self::AutoCompact => {
                "Compacts the context automatically when it gets too large. Saves at once."
            }
            Self::BlockImages => {
                "Replaces each image with a note in model requests, from the next request. Saves at once."
            }
            Self::HideThinking => &interface.show_thinking,
            Self::ShowImages => "Render images inline in terminal",
            Self::ImageWidth => "Preferred inline image width in terminal cells",
            Self::SkillCommands => "Register skills as /skill:name commands",
            Self::SteeringMode => &interface.steering,
            Self::FollowUpMode => &interface.follow_up,
            Self::CopyOnSelect => &interface.copy,
            Self::EditorPadding => "Columns of space on each side of the editor, 0 to 3.",
            Self::AutocompleteMaxVisible => "Rows the completion menu shows, 3 to 20.",
            Self::QuietStartup => {
                "What a terminal shows when it starts: header only keeps the logo and key hints, and on shows no header. Applies from the next start."
            }
            Self::DefaultProjectTrust => {
                "Fallback behavior when no saved trust decision decides project trust"
            }
            Self::DoubleEscapeAction => "What pressing Escape twice on an empty editor opens.",
            Self::TreeFilterMode => "The filter /tree opens with.",
            Self::TuiMode => {
                "Fullscreen uses the alternate screen; regular keeps the terminal's scrollback."
            }
        }
    }

    /// The saved values Enter or Space cycles through, in order.
    fn values(self) -> &'static [&'static str] {
        match self {
            Self::AutoCompact
            | Self::BlockImages
            | Self::HideThinking
            | Self::ShowImages
            | Self::SkillCommands
            | Self::CopyOnSelect => &["true", "false"],
            Self::ImageWidth => &["60", "80", "120"],
            Self::SteeringMode | Self::FollowUpMode => &["one-at-a-time", "all"],
            Self::EditorPadding => &["0", "1", "2", "3"],
            Self::AutocompleteMaxVisible => &["3", "5", "7", "10", "15", "20"],
            Self::QuietStartup => &["true", "header", "false"],
            Self::DefaultProjectTrust => &["ask", "always", "never"],
            Self::DoubleEscapeAction => &["tree", "fork", "none"],
            Self::TreeFilterMode => &["default", "no-tools", "user-only", "labeled-only", "all"],
            Self::TuiMode => &["regular", "fullscreen"],
        }
    }

    /// How the row shows a saved value.
    pub(super) fn display(self, value: &str) -> String {
        match (self, value) {
            (Self::QuietStartup, "false") => "off",
            (Self::QuietStartup, "header") => "header only",
            (Self::QuietStartup, "true") => "on",
            (Self::DefaultProjectTrust, "ask") => "Ask",
            (Self::DefaultProjectTrust, "always") => "Always trust",
            (Self::DefaultProjectTrust, "never") => "Never trust",
            (Self::DoubleEscapeAction, "tree") => "open /tree",
            (Self::DoubleEscapeAction, "fork") => "open /fork",
            (Self::DoubleEscapeAction, "none") => "nothing",
            _ => return safe_text(value),
        }
        .into()
    }

    /// The settings key a change saves.
    fn path(self) -> &'static str {
        match self {
            Self::AutoCompact => "context.auto_compaction",
            Self::BlockImages => "images.block_images",
            Self::HideThinking => "appearance.hide_thinking",
            Self::ShowImages => "ui.terminal.show_images",
            Self::ImageWidth => "ui.terminal.image_width_cells",
            Self::SkillCommands => "ui.skill_commands",
            Self::SteeringMode => "steering_mode",
            Self::FollowUpMode => "follow_up_mode",
            Self::CopyOnSelect => "ui.copy_on_select",
            Self::EditorPadding => "ui.editor_padding_x",
            Self::AutocompleteMaxVisible => "ui.autocomplete_max_visible",
            Self::QuietStartup => "ui.quiet_startup",
            Self::DefaultProjectTrust => "default_project_trust",
            Self::DoubleEscapeAction => "ui.double_escape_action",
            Self::TreeFilterMode => "ui.tree_filter_mode",
            Self::TuiMode => "ui.tui_mode",
        }
    }
}

/// The table of the per-model thinking levels.
const LEVELS_PATH: &str = "thinking.models";

/// What one saved change writes: a setting's key, or one model's level in
/// `[thinking.models]`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(in crate::app) enum Target {
    Setting(Setting),
    Level(String),
}

impl Target {
    pub(super) fn path(&self) -> String {
        match self {
            Self::Setting(setting) => setting.path().into(),
            Self::Level(model) => format!("{LEVELS_PATH}.{}", quoted(model)),
        }
    }
}

/// Limit Connect's single-key writes to paths the settings editor generates.
/// Reconstructing the key also rejects extra segments, comments and aliases.
pub fn is_immediate_preference(path: &str) -> bool {
    if Setting::ALL.iter().any(|setting| setting.path() == path) {
        return true;
    }
    let Some(leaf) = path
        .strip_prefix(LEVELS_PATH)
        .and_then(|rest| rest.strip_prefix('.'))
    else {
        return false;
    };
    let Ok(keys) = toml_edit::Key::parse(leaf) else {
        return false;
    };
    matches!(keys.as_slice(), [model] if !model.get().trim().is_empty()
        && !model.get().contains(char::is_control)
        && quoted(model.get()) == leaf)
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

fn queue_value(mode: QueueMode) -> &'static str {
    match mode {
        QueueMode::OneAtATime => "one-at-a-time",
        QueueMode::All => "all",
    }
}

fn quiet_value(quiet: QuietStartup) -> &'static str {
    match quiet {
        QuietStartup::Off => "false",
        QuietStartup::Header => "header",
        QuietStartup::On => "true",
    }
}

fn trust_value(policy: DefaultProjectTrust) -> &'static str {
    match policy {
        DefaultProjectTrust::Ask => "ask",
        DefaultProjectTrust::Always => "always",
        DefaultProjectTrust::Never => "never",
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

fn layout_value(layout: TerminalMode) -> &'static str {
    match layout {
        TerminalMode::Fullscreen => "fullscreen",
        TerminalMode::Regular => "regular",
    }
}

fn parse_mode(value: &str) -> TuiMode {
    if value == "regular" {
        TuiMode::Regular
    } else {
        TuiMode::Fullscreen
    }
}

/// What `/settings` shows for the settings that save at once: the saved
/// values when it opens, then each change and each refused save's restore.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Shown {
    /// Each setting's saved form, in [`Setting::ALL`] order.
    values: [String; Setting::ALL.len()],
    /// `[thinking.models]`, as saved and as `/settings` changed it.
    pub(super) levels: BTreeMap<String, String>,
}

impl Shown {
    /// The saved values. `hide_thinking` is `[appearance].hide_thinking`,
    /// which the draft reads with the rest of the appearance.
    pub(super) fn new(preferences: &Preferences, hide_thinking: bool) -> Self {
        let ui = preferences.ui;
        let values = Setting::ALL.map(|setting| match setting {
            Setting::AutoCompact => flag(preferences.context.auto_compaction),
            Setting::BlockImages => flag(preferences.images.block_images),
            Setting::HideThinking => flag(hide_thinking),
            Setting::ShowImages => flag(ui.terminal.show_images),
            Setting::ImageWidth => ui.terminal.image_width_cells.to_string(),
            Setting::SkillCommands => flag(ui.skill_commands),
            Setting::SteeringMode => queue_value(preferences.queue.steering).into(),
            Setting::FollowUpMode => queue_value(preferences.queue.follow_up).into(),
            Setting::CopyOnSelect => flag(ui.copy_on_select),
            Setting::EditorPadding => ui.editor_padding_x.to_string(),
            Setting::AutocompleteMaxVisible => ui.autocomplete_max_visible.to_string(),
            Setting::QuietStartup => quiet_value(ui.quiet_startup).into(),
            Setting::DefaultProjectTrust => trust_value(preferences.default_project_trust).into(),
            Setting::DoubleEscapeAction => escape_value(ui.double_escape_action).into(),
            Setting::TreeFilterMode => filter_value(ui.tree_filter_mode).into(),
            Setting::TuiMode => mode_value(ui.tui_mode).into(),
        });
        Self {
            values,
            levels: preferences.thinking.models.clone(),
        }
    }

    pub(super) fn value(&self, setting: Setting) -> &str {
        &self.values[setting.index()]
    }

    pub(super) fn flag(&self, setting: Setting) -> bool {
        self.value(setting) == "true"
    }

    /// Shows `value` for `target`, as a change, a save on its way or a
    /// refused save leaves it.
    pub(super) fn show(&mut self, target: &Target, value: Option<&str>) {
        match target {
            Target::Setting(setting) => {
                self.values[setting.index()] = value.unwrap_or_default().to_owned();
            }
            Target::Level(model) => {
                match value {
                    Some(level) => self.levels.insert(model.clone(), level.to_owned()),
                    None => self.levels.remove(model),
                };
            }
        }
    }

    /// Gives `setting` its next value, or the first when the current one
    /// is not among its values, and returns the value it replaced.
    pub(super) fn cycle(&mut self, setting: Setting) -> String {
        let values = setting.values();
        let next = values
            .iter()
            .position(|value| *value == self.value(setting))
            .map_or(0, |index| (index + 1) % values.len());
        std::mem::replace(&mut self.values[setting.index()], values[next].to_owned())
    }

    /// What each key holds, which the first save over it expects.
    fn saved(&self) -> HashMap<Target, Option<String>> {
        Setting::ALL
            .into_iter()
            .map(|setting| {
                (
                    Target::Setting(setting),
                    Some(self.value(setting).to_owned()),
                )
            })
            .chain(
                self.levels
                    .iter()
                    .map(|(model, level)| (Target::Level(model.clone()), Some(level.clone()))),
            )
            .collect()
    }
}

/// The `Thinking per model` summary on the main page.
pub(super) fn levels_summary(levels: &BTreeMap<String, String>) -> String {
    match levels.len() {
        0 => "none".into(),
        count => format!("{count} configured"),
    }
}

/// One saved change.
struct Write {
    target: Target,
    value: Option<String>,
    /// Ctrl+T's save of whether thinking is hidden. It writes over
    /// whatever is saved, and a failure is silent: the choice still holds
    /// in this terminal.
    quiet: bool,
}

struct Running {
    write: Write,
    /// A later Ctrl+T choice survives even when a subsequent panel
    /// change coalesces its queued save.
    keep_local: bool,
    result: oneshot::Receiver<Result<(), PreferenceRefusal>>,
}

/// The saves of the settings that save at once, which outlive `/settings`:
/// a change saves after the panel closes, and a failed save still restores
/// the value it replaced. Ctrl+T saves on the same queue, so its writes and
/// the panel's land in the order they were made.
#[derive(Default)]
struct Queue {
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

/// The chat's level or effort around the levels `/settings` saves for its
/// model.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ChatLevel {
    session: SessionId,
    /// What the chat showed before the first change not yet saved.
    before: String,
    /// The change that gives the chat that level or effort back.
    restore: ChatModelChange,
    /// What the latest change gave the chat to show.
    set: String,
}

impl Queue {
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
        if let Some(running) = &mut self.running
            && running.write.target == target
        {
            running.keep_local = true;
        }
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

/// The settings that save at once: their saves, and what the event loop
/// and the chat's level wait for.
#[derive(Default)]
pub(in crate::app) struct PreferenceWrites {
    queue: Queue,
    /// A host editor owns the revision for its writes even after the panel
    /// closes. A new panel waits until the queue has drained.
    remote: Option<std::sync::Arc<dyn crate::settings::Session>>,
    /// The layout the TUI mode row switched to, for the event loop.
    layout: Option<TerminalMode>,
    /// The chat's level a refused save restores, with its model, once the
    /// chat change in flight has its answer.
    revert: Option<(String, ChatLevel)>,
    /// Whether a save is running or queued. It turns `false` only after
    /// the last one told an open panel's session about itself, so a draft
    /// save that waits for it starts from the terminal's own writes.
    busy: watch::Sender<bool>,
}

impl PreferenceWrites {
    /// Whether a save is in flight or waiting, or a refused one waits to
    /// restore the chat's level, which the draw tick polls.
    pub(in crate::app) fn saving(&self) -> bool {
        self.queue.outstanding().next().is_some() || self.revert.is_some()
    }

    /// A refused level save can still change this chat until its rollback
    /// finishes. Appearance changes can finish across a chat switch.
    pub(in crate::app) fn saving_chat_level(&self) -> bool {
        !self.queue.chat.is_empty() || self.revert.is_some()
    }

    /// Follows whether a save is running or queued.
    pub(in crate::app) fn watch(&self) -> watch::Receiver<bool> {
        self.busy.subscribe()
    }

    /// The layout to switch the terminal to, once.
    fn take_layout(&mut self) -> Option<TerminalMode> {
        self.layout.take()
    }
}

impl App {
    /// Prepares a `/settings` panel that just read the saved settings:
    /// Show thinking and TUI mode show what this terminal shows, a save
    /// still on its way shows the value it saves, and the first save over
    /// each key expects what the panel read, or what a save on its way
    /// expects.
    pub(in crate::app) fn prepare_preferences(&mut self) {
        let fullscreen = self.fullscreen;
        let hide_thinking = !self.thinking;
        let Some(modal) = &mut self.settings else {
            return;
        };
        let remote = modal.remote_host.is_some();
        modal.interface =
            Interface::new(remote || self.capabilities.images.is_some(), &self.keymap);
        let queue = &mut self.preference_writes.queue;
        let mut saved = modal.shown.saved();
        if remote {
            modal.interface.show_thinking = "Saves the remote host's default at once.".into();
            queue.saved = saved;
            modal.sync_preferences();
            return;
        }
        let shown = &mut modal.shown;
        shown.show(
            &Target::Setting(Setting::HideThinking),
            Some(&flag(hide_thinking)),
        );
        let layout = if fullscreen {
            TerminalMode::Fullscreen
        } else {
            TerminalMode::Regular
        };
        shown.show(
            &Target::Setting(Setting::TuiMode),
            Some(layout_value(layout)),
        );
        for write in queue.outstanding() {
            if let Some(expected) = queue.saved.get(&write.target) {
                saved.insert(write.target.clone(), expected.clone());
            }
            shown.show(&write.target, write.value.as_deref());
        }
        queue.saved = saved;
        modal.sync_preferences();
    }

    /// Applies a setting's new value, which the panel shows, in this
    /// terminal and saves it.
    pub(super) fn change_preference(&mut self, setting: Setting, previous: String) {
        let overlay = self.overlay_open();
        let Some(modal) = &mut self.settings else {
            return;
        };
        let value = modal.shown.value(setting).to_owned();
        let target = Target::Setting(setting);
        if modal.remote_host.is_some() {
            self.preference_writes.remote = Some(modal.session.clone());
        } else if setting == Setting::TuiMode {
            // A layout switch would lose another overlay, so the row keeps
            // the layout.
            if overlay {
                modal.shown.show(&target, Some(&previous));
                self.status = OVERLAYS_OPEN.into();
                return;
            }
            self.status = format!("TUI mode: {value}");
        }
        if self.preference_writes.remote.is_none() {
            self.apply_preference(&target, Some(&value));
        }
        self.preference_writes
            .queue
            .change(target, Some(previous), Some(value));
        self.start_preference_write();
    }

    /// Saves a level chosen for a model, or clears it. Connect only changes
    /// the host default. Locally the choice also applies to the chat when
    /// the selected model is in use, and clearing it gives the
    /// chat the default level; for a Claude or Codex model the level is an
    /// effort, which applies as `ChatModelChange::Effort`, and clearing it
    /// gives the model's default effort. The chat's level before the first
    /// such change waits beside the save, for a refusal to restore.
    pub(super) fn change_model_level(
        &mut self,
        model: String,
        level: Option<String>,
        previous: Option<String>,
        actions: &mpsc::Sender<Action>,
    ) {
        if let Some(modal) = &self.settings
            && modal.remote_host.is_some()
        {
            self.preference_writes.remote = Some(modal.session.clone());
            self.preference_writes
                .queue
                .change(Target::Level(model), previous, level);
            self.start_preference_write();
            return;
        }
        let chat = self.models.state().and_then(|state| {
            let chat_model = state
                .models
                .iter()
                .find(|candidate| candidate.id == model && candidate.id == state.display.model)?;
            if let Some(external) = &chat_model.external {
                let effort = level
                    .clone()
                    .filter(|effort| external.offers_effort(effort))
                    .or_else(|| external.default_effort.clone());
                let shown = effort.clone().unwrap_or_else(|| "off".to_owned());
                let restore = ChatModelChange::Effort(state.preferences.effort.clone());
                return Some((
                    state.session_id,
                    (ChatModelChange::Effort(effort), shown),
                    Some((state.display.thinking.clone(), restore)),
                ));
            }
            let requested = match &level {
                Some(level) => level.clone(),
                None => self.default_level_name(),
            };
            let set = ThinkingLevel::parse(&requested)?.clamp(&chat_model.thinking_levels)?;
            let before = ThinkingLevel::parse(&state.display.thinking)
                .and_then(ThinkingLevel::reasoning)
                .map(|before| {
                    (
                        before.as_str().to_owned(),
                        ChatModelChange::Thinking(before),
                    )
                });
            Some((
                state.session_id,
                (ChatModelChange::Thinking(set), set.as_str().to_owned()),
                before,
            ))
        });
        self.preference_writes
            .queue
            .change(Target::Level(model.clone()), previous, level);
        self.start_preference_write();
        let Some((session, (change, set), before)) = chat else {
            return;
        };
        if self.set_chat_thinking_quietly(actions, change)
            && let Some((before, restore)) = before
        {
            self.preference_writes
                .queue
                .chat
                .entry(model)
                .and_modify(|chat| chat.set.clone_from(&set))
                .or_insert(ChatLevel {
                    session,
                    before,
                    restore,
                    set,
                });
        }
    }

    /// The level a model without a level of its own uses: the saved
    /// `[thinking].default`, else the backend's default the chat's model
    /// state reports, else `high`.
    pub(super) fn default_level_name(&self) -> String {
        self.settings
            .as_ref()
            .and_then(|modal| modal.saved_default_level())
            .or_else(|| {
                self.models
                    .state()
                    .and_then(|state| state.thinking_default.clone())
            })
            .unwrap_or_else(|| ReasoningLevel::High.as_str().to_owned())
    }

    /// Returns the chat to its level from before a refused level save for
    /// its model, once no chat change waits for its answer, and only while
    /// the chat still shows the level that save gave it: a change made
    /// since stays. Returns whether it settled the return.
    fn revert_chat_level(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        if self.preference_writes.revert.is_none() || self.chat_change_pending() {
            return false;
        }
        let Some((model, chat)) = self.preference_writes.revert.take() else {
            return false;
        };
        let unchanged = self.models.state().is_some_and(|state| {
            state.session_id == chat.session
                && state.display.model == model
                && state.display.thinking == chat.set
        });
        if unchanged && chat.before != chat.set {
            self.set_chat_thinking_quietly(actions, chat.restore);
        }
        true
    }

    /// Saves Ctrl+T's choice as `appearance.hide_thinking`: only that key
    /// changes, on the queue `/settings` uses, so a Ctrl+T and a **Show
    /// thinking** change land in the order they were made, and the newest
    /// choice is saved last. Without a settings file the write is refused
    /// and creates none, since a new file would hold every default; the
    /// choice still holds here.
    pub(in crate::app) fn save_hide_thinking(&mut self, hide: bool) {
        if self.paths.as_ref().is_none_or(|paths| paths.is_remote())
            || self.settings_source.is_none()
        {
            return;
        }
        self.preference_writes
            .queue
            .change_quietly(Target::Setting(Setting::HideThinking), Some(flag(hide)));
        self.start_preference_write();
    }

    /// Whether something other than `/settings` is open over the chat,
    /// which a layout switch would lose.
    fn overlay_open(&self) -> bool {
        self.search.is_some()
            || self.models.modal.is_some()
            || self.permissions.selector.is_some()
            || self.input.observer.is_some()
            || self.tree.is_some()
            || self.rename_dialog.is_some()
            || self.delete_dialog.is_some()
            || self.import_prompt.is_some()
    }

    /// What a value does in this terminal at once. The rest is read when it
    /// is used, such as the double-Escape action, or by the daemon.
    fn apply_preference(&mut self, target: &Target, value: Option<&str>) {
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
            Setting::ShowImages => ui.terminal.show_images = value == "true",
            Setting::ImageWidth => {
                ui.terminal.image_width_cells =
                    value.parse().unwrap_or(ui.terminal.image_width_cells);
            }
            Setting::SkillCommands => ui.skill_commands = value == "true",
            Setting::CopyOnSelect => ui.copy_on_select = value == "true",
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
                self.preference_writes.layout = Some(ui.tui_mode.into());
            }
            // The daemon reads these at the next model request, trust
            // check or delivery of queued messages, even in a running turn.
            Setting::BlockImages
            | Setting::DefaultProjectTrust
            | Setting::SteeringMode
            | Setting::FollowUpMode => {}
        }
        self.apply_ui(ui);
    }

    /// Starts the oldest queued save unless one is running, then says
    /// whether any is left for a draft save to wait for.
    fn start_preference_write(&mut self) {
        self.start_next_write();
        let busy = self.preference_writes.queue.outstanding().next().is_some();
        if !busy {
            self.preference_writes.remote = None;
        }
        self.preference_writes
            .busy
            .send_if_modified(|was| std::mem::replace(was, busy) != busy);
    }

    fn start_next_write(&mut self) {
        let queue = &mut self.preference_writes.queue;
        if queue.running.is_some() {
            return;
        }
        let Some(write) = queue.queued.pop_front() else {
            return;
        };
        let expected = queue.saved.get(&write.target).cloned().flatten();
        let (sender, result) = oneshot::channel();
        match (self.paths.as_ref(), self.settings_source.as_deref()) {
            (Some(paths), _) if paths.is_remote() => {
                let save = self.preference_writes.remote.as_ref().and_then(|session| {
                    session.replace_preference(
                        &write.target.path(),
                        expected.as_deref(),
                        write.value.as_deref(),
                    )
                });
                if let Some(save) = save {
                    tokio::spawn(async move {
                        let _ = sender.send(save.await);
                    });
                } else {
                    let _ = sender.send(Err(PreferenceRefusal::Failed(
                        "Remote setting unavailable.".into(),
                    )));
                }
            }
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
        queue.running = Some(Running {
            write,
            result,
            keep_local: false,
        });
    }

    /// Takes a finished save, as [`App::preference_write_finished`]
    /// describes, and restores the chat's level a refused one left waiting.
    pub(in crate::app) fn poll_preference_writes(
        &mut self,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        let reverted = self.revert_chat_level(actions);
        let Some(running) = &mut self.preference_writes.queue.running else {
            return reverted;
        };
        let outcome = match running.result.try_recv() {
            Ok(outcome) => outcome,
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(oneshot::error::TryRecvError::Closed) => Err(write_stopped()),
        };
        self.preference_write_finished(outcome, actions);
        true
    }

    /// Waits for the saves still running or queued when the terminal
    /// quits, for at most [`EXIT_WAIT`], so a change made just before
    /// quitting is kept.
    pub(in crate::app) async fn finish_preference_writes(
        &mut self,
        actions: &mpsc::Sender<Action>,
    ) {
        self.finish_preference_writes_within(actions, EXIT_WAIT)
            .await;
    }

    async fn finish_preference_writes_within(
        &mut self,
        actions: &mpsc::Sender<Action>,
        limit: Duration,
    ) {
        let deadline = tokio::time::Instant::now() + limit;
        while let Some(running) = &mut self.preference_writes.queue.running {
            let outcome = match tokio::time::timeout_at(deadline, &mut running.result).await {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(_)) => Err(write_stopped()),
                Err(_) => return,
            };
            self.preference_write_finished(outcome, actions);
        }
    }

    /// Ends the running save with its outcome and starts the next one. A
    /// saved one tells an open `/settings` panel, so its draft's next save
    /// starts from it. A refused save restores the value the key showed
    /// before its first unsaved change, in the panel and in this terminal,
    /// and the status says why; a saved one says nothing. A refused save of
    /// Ctrl+T's choice says nothing either and restores nothing.
    fn preference_write_finished(
        &mut self,
        outcome: Result<(), PreferenceRefusal>,
        actions: &mpsc::Sender<Action>,
    ) {
        let remote = self.preference_writes.remote.is_some();
        let queue = &mut self.preference_writes.queue;
        let Some(Running {
            write, keep_local, ..
        }) = queue.running.take()
        else {
            return;
        };
        match outcome {
            Ok(()) => {
                queue
                    .saved
                    .insert(write.target.clone(), write.value.clone());
                if !queue
                    .outstanding()
                    .any(|other| other.target == write.target)
                {
                    queue.restore.remove(&write.target);
                    if let Target::Level(model) = &write.target {
                        queue.chat.remove(model);
                    }
                } else if !keep_local && matches!(write.target, Target::Setting(_)) {
                    // A later change is still queued. On refusal return to
                    // this saved value, preserving a later Ctrl+T choice.
                    queue
                        .restore
                        .insert(write.target.clone(), write.value.clone());
                }
                // Before the next save starts, so the panel's session finds
                // this save alone.
                if let Some(modal) = &self.settings
                    && modal.remote_host.is_some() == remote
                {
                    modal.note_preference(&write.target.path());
                }
                // `/reload` applies the saved Show thinking choice only when
                // it changed since this terminal applied or saved it.
                if !remote && write.target == Target::Setting(Setting::HideThinking) {
                    let default = quip_types::Appearance::default().hide_thinking;
                    let saved = write
                        .value
                        .as_deref()
                        .map_or(default, |value| value == "true");
                    self.saved_hide_thinking = Some(saved);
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
                if write.target == Target::Setting(Setting::DefaultProjectTrust) {
                    self.trust_policy_saved(actions);
                }
            }
            Err(_) if write.quiet => {
                if !queue
                    .outstanding()
                    .any(|other| other.target == write.target)
                {
                    queue.restore.remove(&write.target);
                }
            }
            Err(refusal) => {
                // Ctrl+T's choice, made after this change, still saves.
                queue
                    .queued
                    .retain(|queued| queued.quiet || queued.target != write.target);
                let restore = queue
                    .restore
                    .remove(&write.target)
                    .unwrap_or_else(|| queue.saved.get(&write.target).cloned().flatten());
                let chat = match &write.target {
                    Target::Level(model) => {
                        queue.chat.remove(model).map(|chat| (model.clone(), chat))
                    }
                    Target::Setting(_) => None,
                };
                if let Some(modal) = &mut self.settings
                    && modal.remote_host.is_some() == remote
                {
                    modal.shown.show(&write.target, restore.as_deref());
                    modal.sync_preferences();
                }
                if !remote && write.target == Target::Setting(Setting::TuiMode) {
                    // Only fullscreen has a search to lose.
                    self.search = None;
                }
                if !remote {
                    self.apply_preference(&write.target, restore.as_deref());
                }
                self.status = match refusal {
                    PreferenceRefusal::Changed => CHANGED_ELSEWHERE.into(),
                    PreferenceRefusal::Failed(reason) => {
                        format!("Could not save settings: {}", safe_text(&reason))
                    }
                };
                // The chat's level reverts too, now or after the receipt of
                // the chat change the level made.
                if chat.is_some() {
                    self.preference_writes.revert = chat;
                    self.revert_chat_level(actions);
                }
            }
        }
        self.start_preference_write();
    }

    /// Switches the terminal to the layout the TUI mode row chose.
    /// `layout` is the terminal's layout, and `chat_layout` the one a chat
    /// attached later keeps. Returns whether the screen needs drawing.
    pub(in crate::app) fn switch_layout(
        &mut self,
        terminal: &mut TerminalGuard,
        layout: &mut TerminalMode,
        chat_layout: &mut TerminalMode,
    ) -> Result<bool, TuiError> {
        let Some(mode) = self
            .preference_writes
            .take_layout()
            .filter(|mode| mode != layout)
        else {
            return Ok(false);
        };
        if self.fullscreen {
            self.release_images();
        }
        terminal.switch_layout(mode)?;
        *layout = mode;
        *chat_layout = mode;
        self.fullscreen = mode == TerminalMode::Fullscreen;
        Ok(true)
    }
}

fn write_stopped() -> PreferenceRefusal {
    PreferenceRefusal::Failed("the settings write stopped".into())
}

#[cfg(test)]
mod tests;
