//! Chat-local model controls based on the upstream 1.8.0 selectors and shortcuts.
//! See ../../UPSTREAM-LICENSE for the upstream MIT notice.
//!
//! `/model` selects a model, then lets the user choose its reasoning effort,
//! context ceiling and side-agent hints. `/effort` goes to the second step.
//! `/thinking` opens the thinking selector, where Ctrl+S sets the chat's
//! level, as Enter does, and opens the default thinking level for new chats
//! in `/settings` on that level. Enter on a curated model that is not
//! installed opens the install screens of [`install`]. Ctrl+S on a managed
//! model applies the panel and opens that model in the settings picker.
//! On hosts with GPU controls, Tab opens GPU Allocation and Shift+Tab
//! switches the model list between the full catalog and the chat's scope.

use super::{App, input::dialog_key, probe::compaction_trigger, render::context_window};
use crate::keymap::{
    Action as KeyAction,
    Action::{
        AppModelCycleForward, AppModelsClearAll, AppModelsDownload, AppModelsEnableAll,
        AppModelsRemove, AppModelsReorderDown, AppModelsReorderUp, AppModelsSave,
        AppModelsToggleProvider, AppThinkingCycle, AppThinkingSave, TuiSelectCancel,
        TuiSelectConfirm, TuiSelectDown, TuiSelectPageDown, TuiSelectPageUp, TuiSelectUp,
    },
    Keymap, order,
};
use crate::{
    editor::Editor,
    network::Action,
    settings::{CatalogModel, CatalogModelState, InstallFacts, ModelCatalog, ModelSwitch},
    transcript::safe_text,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_types::{
    ChatModel, ChatModelChange, ChatModelState, ChatModelUpdate, DisplayProfile,
    ExternalProviderId, FULL_CONTEXT_TOKENS, ModelJob, ProviderState, ReasoningLevel, SessionId,
    ThinkingLevel,
    fuzzy::{fuzzy_match, is_js_whitespace},
};
use ratatui::{
    style::Modifier,
    text::{Line, Span},
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};
use unicode_width::UnicodeWidthStr;

// Without a probed terminal, the fallback styles give `dim`, `muted` and
// every other neutral role the same DIM style, so unit tests resolve each
// role to a color of its own to tell which role a line uses.
#[cfg(not(test))]
use crate::palette::role;
#[cfg(test)]
use tests::role;

pub(super) mod allocation;
mod effort;
pub(super) mod install;
mod inventory;
mod preparation;
mod reduction;
mod removal;

const VISIBLE_ITEMS: usize = 10;
/// Rows the panel draws besides its model list, plus the surrounding dock.
const PANEL_CHROME_ROWS: u16 = 15;

#[derive(PartialEq, Eq)]
pub(super) enum LoadLabel {
    VersionOnly,
    Idle(String),
    Status(String),
}

pub(super) struct FooterModel<'a> {
    pub label: &'a str,
    pub expanded: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub reasoning: bool,
}

#[derive(Default)]
pub(super) struct Controls {
    state: Option<Box<ChatModelState>>,
    pub(super) load: Option<(String, quip_types::ModelLoad, Instant)>,
    /// The first read finished without a usable response. A later read
    /// can still populate the picker and the footer.
    pub(super) read_failed: bool,
    reduction: reduction::Review,
    pub(super) modal: Option<Modal>,
    requested: Option<Requests>,
    /// A confirmed panel edit retains exactly the revision the user saw
    /// while it waits for a free slot on the worker channel.
    unsent: Option<ChatModelUpdate>,
    saving: bool,
    /// Keep the original window until the save reply. A background read
    /// can show the new size before that reply arrives.
    context_before_save: Option<u64>,
    /// The pending thinking change came from `/effort`, so report it as effort.
    effort_alias: bool,
    /// The pending model change came from Ctrl+P, so report it as a switch.
    cycled: bool,
    /// A hardware probe runs, so the context row is read-only.
    pub(super) probing: bool,
    /// The memory mode production runs, from the daemon's capacity status.
    pub(super) memory: Option<quip_types::MemoryMode>,
    /// The pending level or effort change came from a level `/settings`
    /// saved for the chat's model, which reports only a refusal.
    quiet: bool,
    /// Why Ctrl+S in `/thinking` could not open `/settings`, which the
    /// receipt of the chat change it sent reports beside the chat's level.
    default_refused: Option<String>,
    /// The curated models the panel lists beside the daemon's.
    catalog: CatalogRead,
    /// The service's model install jobs and the screen that shows one.
    pub(super) installs: install::Installs,
    preparing: Option<preparation::Preparation>,
    pub(super) removal: Option<removal::Removal>,
}

/// `/model`'s curated models, which the host reads again off the UI thread
/// each time the panel opens.
#[derive(Default)]
struct CatalogRead {
    /// The newest answer, shown while the next read runs: `None` before the
    /// first answer, and `Some(None)` from a host that offers no catalog,
    /// which is not asked again.
    latest: Option<Option<ModelCatalog>>,
    reading: Option<oneshot::Receiver<Option<ModelCatalog>>>,
    /// A job finished after the outstanding snapshot began.
    refresh: bool,
    /// When the running read started.
    started: Option<Instant>,
}

/// How long the first read may take before the panel says it is slow, as a
/// stalled network volume can make it.
const SLOW_CATALOG: Duration = Duration::from_secs(4);

/// The provider the daemon names for a model it reaches at an inference
/// server Quip does not manage, `quip daemon run --endpoint` included.
const INFERENCE_SERVER: &str = "OpenAI-compatible";

/// Where the panel's first read of the curated models stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Checking {
    /// Answered, or no read runs.
    #[default]
    Done,
    Running,
    /// Running for longer than [`SLOW_CATALOG`].
    Slow,
}

/// Preserve the actual commands, including keyboard cycles. Which model
/// offers a given effort can change with the preceding command's reply.
struct Requests {
    session_id: SessionId,
    reading: bool,
    items: VecDeque<Request>,
}

const MAX_REQUESTS: usize = 64;

pub(super) enum Request {
    Model(String),
    Effort(String),
    Thinking(String),
    Scope,
    CycleModel { backwards: bool },
    CycleThinking,
}

pub(super) struct Modal {
    mode: Mode,
    /// The GPU draft is separate from the chat's model and effort edits.
    allocation: Option<Box<super::settings::Modal>>,
    remote_allocation: bool,
    remote_read: Option<tokio::sync::oneshot::Receiver<Result<crate::settings::Snapshot, String>>>,
    remote_error: Option<String>,
    search: Editor,
    selected: usize,
    /// Preserve a deliberate choice when a catalog read finishes mid-search.
    navigated: bool,
    /// The panel's curated models: Installed and Available sections, or a
    /// note for an external endpoint. `None` lists the daemon's models
    /// alone, as before the catalog.
    catalog: Option<ModelCatalog>,
    /// The host's first read of the catalog.
    checking: Checking,
    /// The service's install jobs, for the curated rows.
    installs: install::PanelView,
    /// The engine plan's target can differ from the catalog's saved default.
    pub(super) probe_model: Option<String>,
    /// Open the default picker only after this chat's edit succeeds. Closing
    /// the panel while the edit is in flight cancels the shortcut.
    pending_default: Option<String>,
}

enum Mode {
    Panel(Panel),
    Thinking,
    Scope { enabled: Vec<String> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    List,
    Effort,
    Context,
    SideAgents,
}

/// Only a daemon offering the override reports the global default.
fn side_agent_default(state: &ChatModelState) -> Option<bool> {
    state
        .turn_preferences
        .as_ref()?
        .default_encourage_side_agents
}

fn side_agent_label(choice: Option<bool>, default: Option<bool>) -> &'static str {
    match (choice, default) {
        (Some(true), _) => "On",
        (Some(false), _) => "Off",
        (None, Some(true)) => "Use default (On)",
        (None, Some(false)) => "Use default (Off)",
        (None, None) => "Use default",
    }
}

fn changes_side_agents(change: &ChatModelChange) -> bool {
    match change {
        ChatModelChange::EncourageSideAgents(_) => true,
        ChatModelChange::Batch(changes) => changes.iter().any(changes_side_agents),
        _ => false,
    }
}

/// The second step always has a starting row. Skip an empty list of levels
/// when the chat has another control, preserving older daemons' navigation.
fn panel_controls(state: &ChatModelState, model: Option<&ChatModel>) -> Vec<Focus> {
    let mut controls = Vec::with_capacity(3);
    let hints = side_agent_default(state).is_some() && model.is_some();
    if !hints
        || model.is_some_and(|model| match &model.external {
            Some(external) => !external.efforts.is_empty(),
            None => !model.thinking_levels.is_empty(),
        })
    {
        controls.push(Focus::Effort);
    }
    if context_view(state, model).is_some() {
        controls.push(Focus::Context);
    }
    if hints {
        controls.push(Focus::SideAgents);
    }
    controls
}

#[derive(Clone, Copy)]
struct PanelOptions {
    probing: bool,
    memory: Option<quip_types::MemoryMode>,
    allocation: bool,
}

/// Drafts for both steps. Only the second Enter applies them. A row the
/// user has not changed keeps following the chat's saved value.
struct Panel {
    scoped: bool,
    focus: Focus,
    /// Escape returns to model selection unless opened with /effort.
    direct_effort: bool,
    /// The model the user moved to in the list when it differs from the
    /// chat's model. `None` follows the chat's model, including a switch
    /// saved by another client while the panel is open.
    model: Option<String>,
    /// The chosen level, clamped to the model's current offerings.
    effort: String,
    effort_changed: bool,
    /// The ceiling the user moved to and the model it is for. Each model has
    /// its own choices, so a draft for another model is ignored.
    /// An inner None explicitly resets the choice to automatic.
    context: Option<(String, Option<u64>)>,
    /// A held automatic chat can require confirmation even though its
    /// public preference still says Auto. Recheck on each edit.
    held_auto: bool,
    /// An untouched row follows the saved chat choice. Some(None) clears
    /// the override so this chat follows the global default.
    side_agents: Option<Option<bool>>,
}

enum Effect {
    Stay,
    Close,
    Change(ChatModelChange),
    /// Re-run the hardware probe from the context row.
    Probe(String),
    /// Ctrl+S in the thinking selector: the chat's level or effort, and
    /// where `/settings` saves it as a default.
    OpenDefault(ChatModelChange),
    /// Apply the same drafts as Enter and preselect this model in settings.
    ModelDefault(String, Option<ChatModelChange>),
    /// Enter on a curated model the daemon does not serve: say how to get
    /// it, since the panel cannot install or switch to it.
    Catalog(Box<CatalogRow>),
    /// Explicit shortcut on an available model. Enter still reviews it.
    Download(Box<CatalogRow>),
    Remove(String),
}

struct Item {
    value: Value,
    label: String,
    description: String,
    marked: bool,
    search: String,
    section: Section,
    /// How well the search matches, lower being better; 0 without one.
    score: f64,
}

enum Value {
    Change(ChatModelChange),
    Catalog(Box<CatalogRow>),
}

/// A curated model the daemon does not serve.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct CatalogRow {
    id: String,
    name: String,
    size: String,
    state: CatalogModelState,
    download: String,
    setup: String,
    switch: ModelSwitch,
    /// What the install confirmation shows.
    install: InstallFacts,
    /// The service may take installs: it has not said it cannot.
    installs: bool,
    /// The job that installs it, while one runs.
    job: Option<ModelJob>,
    /// Its newest job, when that failed.
    failed: Option<ModelJob>,
}

/// Where the panel sends a user to change the default model.
const SETTINGS_MODEL_ROW: &str = "in /settings on the Model row";

impl CatalogRow {
    fn can_prepare(&self) -> bool {
        self.state == CatalogModelState::Installed
            && matches!(
                self.switch,
                ModelSwitch::SettingsNextTurn | ModelSwitch::Settings
            )
            && self.job.is_none()
    }

    /// What Enter copies: the command the detail line names first, or
    /// nothing when the next step is in `/settings`.
    fn command(&self) -> Option<&str> {
        use CatalogModelState as State;
        match (&self.switch, &self.state) {
            (ModelSwitch::UnreadableSettings { doctor, .. }, _) => Some(doctor),
            (ModelSwitch::Setup | ModelSwitch::SettingsNextTurn, State::EarlierInstall)
            | (ModelSwitch::Setup, State::Installed) => Some(&self.setup),
            (_, State::Installed) => None,
            _ => Some(&self.download),
        }
    }

    /// What the panel says under the list while the row is highlighted, and
    /// the notice Enter leaves.
    fn detail(&self) -> String {
        use CatalogModelState as State;
        let (name, size, download, setup) = (&self.name, &self.size, &self.download, &self.setup);
        let row = SETTINGS_MODEL_ROW;
        match (&self.state, &self.switch) {
            (_, ModelSwitch::UnreadableSettings { reason, doctor }) => format!(
                "Quip could not read its settings ({reason}), so it could not check {name}. Run \
                 `{doctor}` in a terminal to see what to fix."
            ),
            (State::Unknown(reason), _) => format!(
                "Quip could not check the files of {name} ({reason}). Run `{download}` in a \
                 terminal to download or verify it, {size}."
            ),
            (State::Installed, ModelSwitch::Setup) => format!(
                "{name} is downloaded. Run `{setup}` in a terminal to set up Quip's managed engine \
                 with it."
            ),
            (State::Installed, _) => self.prepare_detail(false),
            (State::EarlierInstall, ModelSwitch::Setup) => format!(
                "Your earlier install has {name}. Run `{setup}` in a terminal to verify its files \
                 and set up Quip's managed engine with it, with no download."
            ),
            (State::EarlierInstall, ModelSwitch::SettingsNextTurn) => format!(
                "Your earlier install has {name}. Run `{setup}` in a terminal to verify its files \
                 and switch to it, with no download."
            ),
            (
                State::NotDownloaded | State::EarlierInstall,
                ModelSwitch::Settings | ModelSwitch::SettingsNextTurn,
            ) => format!(
                "Run `{download}` in a terminal to download {name}, {size}, then choose it {row}."
            ),
            (State::NotDownloaded, ModelSwitch::Setup) => format!(
                "Run `{setup}` in a terminal to download {name}, {size}, and set up Quip's \
                 managed engine with it, or `{download}` to download it only."
            ),
            (State::Partial(present), switch) => {
                let partly = format!("{name} is partly downloaded, {present} of {size}.");
                match switch {
                    ModelSwitch::Settings | ModelSwitch::SettingsNextTurn => format!(
                        "{partly} Run `{download}` in a terminal to finish the download, then \
                         choose it {row}."
                    ),
                    _ => format!(
                        "{partly} Run `{setup}` in a terminal to finish it and set up Quip's \
                         managed engine with it, or `{download}` to finish the download only."
                    ),
                }
            }
            (State::Unverified, switch) => {
                let unverified = format!("{name} is downloaded but not verified.");
                match switch {
                    ModelSwitch::Settings | ModelSwitch::SettingsNextTurn => format!(
                        "{unverified} Run `{download}` in a terminal to verify it, with no \
                         download, then choose it {row}."
                    ),
                    _ => format!(
                        "{unverified} Run `{setup}` in a terminal to verify it and set up Quip's \
                         managed engine with it, or `{download}` to verify it only."
                    ),
                }
            }
        }
    }
}

/// A run of the panel's list under one header. Searching keeps the
/// sections in this order.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Section {
    /// The daemon's models without the catalog: no header.
    Plain,
    Installed,
    /// The models of an inference server Quip does not manage, which are
    /// not installed on this host.
    Server,
    /// One external provider's models, in the order the daemon lists the
    /// providers, under the provider's name.
    Provider(usize, String),
    Available,
}

impl Section {
    fn header(&self) -> Option<&str> {
        match self {
            Self::Plain => None,
            Self::Installed => Some("Installed"),
            Self::Server => Some("Inference server"),
            Self::Provider(_, name) => Some(name),
            Self::Available => Some("Available"),
        }
    }
}

impl Item {
    fn change(&self) -> Option<&ChatModelChange> {
        match &self.value {
            Value::Change(change) => Some(change),
            Value::Catalog(_) => None,
        }
    }

    fn catalog(&self) -> Option<&CatalogRow> {
        match &self.value {
            Value::Catalog(row) => Some(row),
            Value::Change(_) => None,
        }
    }
}

impl Controls {
    pub(super) fn install_open(&self) -> bool {
        self.installs.screen.is_some() || self.preparing.is_some()
    }

    /// Whether the panel or one of its model management dialogs shows.
    pub(super) fn shown(&self) -> bool {
        self.modal.is_some()
            || self.install_open()
            || self.removal.is_some()
            || self.reduction.prompt.is_some()
    }

    pub(super) fn profile(&self) -> Option<&DisplayProfile> {
        Some(&self.state.as_ref()?.display)
    }

    pub(super) fn state(&self) -> Option<&ChatModelState> {
        self.state.as_deref()
    }

    /// Shows a changed `[context].auto_compaction` in the footer at once,
    /// until the chat's model state is read again.
    pub(super) fn show_automatic_compaction(&mut self, automatic: bool) {
        if let Some(state) = &mut self.state {
            state.display.automatic_compaction = automatic;
            if let Some(policy) = &mut state.display.context_policy {
                policy.automatic = automatic;
            }
        }
    }

    /// Consume every sample, but only request a frame for a visible change.
    pub(super) fn refresh_load_label(&self, last: &mut Option<LoadLabel>, now: Instant) -> bool {
        let next = self.load_label(now);
        if *last == next {
            return false;
        }
        *last = next;
        true
    }

    pub(super) fn load_label(&self, now: Instant) -> Option<LoadLabel> {
        use quip_types::ModelLoad;
        let (id, load, observed) = self.load.as_ref()?;
        let model = current_model(self.state.as_deref()?)?;
        if model.local.is_none() || model.id != *id {
            return None;
        }
        // Do not assume the terminal and daemon share a wall clock.
        let age = now.saturating_duration_since(*observed);
        if age > Duration::from_secs(10) {
            return Some(LoadLabel::Status("Model status pending".into()));
        }
        Some(LoadLabel::Status(match *load {
            ModelLoad::Active | ModelLoad::Unloaded => return Some(LoadLabel::VersionOnly),
            ModelLoad::IdleExpired => "Idle timeout reached".into(),
            ModelLoad::Loading => "Loading model…".into(),
            ModelLoad::Loaded => "Loaded".into(),
            ModelLoad::Unloading => "Unloading…".into(),
            ModelLoad::Checking => "Checking model…".into(),
            ModelLoad::Idle { remaining_ms } => {
                let seconds = remaining_ms
                    .saturating_sub(age.as_millis() as u64)
                    .div_ceil(1000);
                if seconds == 0 {
                    "Checking model…".into()
                } else {
                    return Some(LoadLabel::Idle(if seconds < 3600 {
                        format!("{}:{:02}", seconds / 60, seconds % 60)
                    } else {
                        format!("{}h {:02}m", seconds / 3600, seconds / 60 % 60)
                    }));
                }
            }
        }))
    }

    /// Read the current row once per frame. Qualify its label only when
    /// the user's cycle can move between different providers.
    pub(super) fn footer_model(&self) -> Option<FooterModel<'_>> {
        let state = self.state.as_ref()?;
        let model = current_model(state)?;
        let scope = &state.preferences.scoped_models;
        let mut pool = state
            .models
            .iter()
            .filter(|row| scope.is_empty() || scope.contains(&row.id));
        let several = pool
            .next()
            .is_some_and(|first| pool.any(|row| row.provider != first.provider));
        let name = picker_name(model);
        Some(FooterModel {
            label: model.label(),
            expanded: (name != model.label()).then_some(name),
            provider: several.then_some(model.provider.as_str()),
            reasoning: model
                .external
                .as_ref()
                .is_some_and(|info| !info.efforts.is_empty())
                || model
                    .thinking_levels
                    .iter()
                    .any(|level| *level != ReasoningLevel::Off),
        })
    }
}

impl App {
    pub(super) fn request_chat_model(&mut self, actions: &mpsc::Sender<Action>, request: Request) {
        self.queue_chat_model(actions, request);
    }

    /// The caller keeps a typed command in the editor if we cannot accept it.
    pub(super) fn queue_chat_model(
        &mut self,
        actions: &mpsc::Sender<Action>,
        request: Request,
    ) -> bool {
        let Some(session_id) = self.session.as_ref().map(|session| session.id) else {
            self.status = "Open a chat before changing its model or thinking level.".into();
            return false;
        };
        // A selector only needs the current snapshot. A busy or
        // disconnected worker must not prevent inspecting its contents.
        let inspect = match &request {
            Request::Model(query) | Request::Effort(query) | Request::Thinking(query) => {
                query.is_empty()
            }
            Request::Scope => true,
            Request::CycleModel { .. } | Request::CycleThinking => false,
        };
        if !self.chat_change_pending() && self.models.state.is_some() && inspect {
            self.resolve_chat_model(actions, request);
            return true;
        }
        if self.switching || actions.is_closed() {
            self.status = "Chat unavailable. Draft preserved.".into();
            return false;
        }
        if !self.chat_change_pending() && self.models.state.is_some() && actions.capacity() > 0 {
            self.resolve_chat_model(actions, request);
            return true;
        }
        let queue = self.models.requested.get_or_insert_with(|| Requests {
            session_id,
            reading: false,
            items: VecDeque::new(),
        });
        if queue.session_id != session_id || queue.items.len() >= MAX_REQUESTS {
            self.status = "The chat model queue is busy. Draft preserved.".into();
            return false;
        }
        queue.items.push_back(request);
        if !self.apply_requested_chat_model(actions) {
            self.status = "Chat model command queued.".into();
        }
        true
    }

    fn resolve_chat_model(&mut self, actions: &mpsc::Sender<Action>, request: Request) {
        let Some(state) = &self.models.state else {
            return;
        };
        let scoped = !state.preferences.scoped_models.is_empty();
        let effort_request = matches!(request, Request::Effort(_));
        let cycle_request = matches!(request, Request::CycleModel { .. });
        let change = match request {
            Request::Model(query) => {
                let pool = model_pool(state, scoped);
                if query.is_empty() {
                    self.open_panel(Focus::List, "");
                    return;
                }
                let mut matches = pool.into_iter().filter(|model| exact_model(&query, model));
                let exact = matches.next().filter(|_| matches.next().is_none());
                if let Some(model) = exact {
                    ChatModelChange::Model(model.id.clone())
                } else {
                    self.open_panel(Focus::List, &query);
                    return;
                }
            }
            Request::Effort(query) if query.is_empty() => {
                self.open_panel(Focus::Effort, "");
                return;
            }
            Request::Thinking(query) if query.is_empty() => {
                self.open_model_modal(Mode::Thinking, "");
                return;
            }
            Request::Effort(query) | Request::Thinking(query)
                if current_model(state).is_some_and(|model| model.external.is_some()) =>
            {
                let noun = if effort_request { "effort" } else { "thinking" };
                let efforts = current_efforts(state);
                let Some(effort) = efforts
                    .iter()
                    .find(|effort| effort.eq_ignore_ascii_case(&query))
                else {
                    self.status = if efforts.is_empty() {
                        "Current model does not support reasoning effort.".into()
                    } else {
                        format!(
                            "Unknown {noun} level \"{}\". Available levels: {}.",
                            safe_text(&query),
                            efforts.join(", ")
                        )
                    };
                    return;
                };
                ChatModelChange::Effort(Some(effort.clone()))
            }
            Request::Effort(query) | Request::Thinking(query) => {
                let noun = if effort_request { "effort" } else { "thinking" };
                let levels = thinking_levels(state);
                let Some(level) = levels
                    .iter()
                    .copied()
                    .find(|level| level.as_str().eq_ignore_ascii_case(&query))
                else {
                    let levels = levels
                        .iter()
                        .map(|level| level.as_str())
                        .collect::<Vec<_>>();
                    self.status = if levels.is_empty() {
                        if effort_request {
                            "Current model does not support reasoning effort.".into()
                        } else {
                            "Current model does not support thinking.".into()
                        }
                    } else {
                        format!(
                            "Unknown {noun} level \"{}\". Available levels: {}.",
                            safe_text(&query),
                            levels.join(", ")
                        )
                    };
                    return;
                };
                ChatModelChange::Thinking(level)
            }
            Request::Scope => {
                let enabled = scope_selection(state);
                self.open_model_modal(Mode::Scope { enabled }, "");
                return;
            }
            Request::CycleModel { backwards } => {
                let models = model_pool(state, scoped);
                let selected = models
                    .iter()
                    .position(|model| model.id == state.display.model);
                let Some(next) = cycle_index(selected, models.len(), backwards) else {
                    self.status = match (models.is_empty(), scoped) {
                        (true, _) => "No models available",
                        (_, true) => "Only one model in scope",
                        _ => "Only one model available",
                    }
                    .into();
                    return;
                };
                let next = models[next];
                let switch = ChatModelChange::Model(next.id.clone());
                // A level the chat's scope gives the model goes with it as
                // one revision, clamped to the model's levels, as the
                // reference CLI's scoped cycling applies it. Otherwise the
                // daemon picks the level as for any model switch.
                match state
                    .preferences
                    .scoped_thinking
                    .get(&next.id)
                    .copied()
                    .and_then(|level| level.clamp(&next.thinking_levels))
                {
                    Some(level) => {
                        ChatModelChange::Batch(vec![switch, ChatModelChange::Thinking(level)])
                    }
                    None => switch,
                }
            }
            Request::CycleThinking
                if current_model(state).is_some_and(|model| model.external.is_some()) =>
            {
                // Shift+Tab walks the model's efforts (EP §6.3).
                let efforts = current_efforts(state);
                let selected = efforts
                    .iter()
                    .position(|effort| *effort == state.display.thinking);
                let Some(next) = cycle_index(selected, efforts.len(), false) else {
                    self.status = "Current model does not support thinking.".into();
                    return;
                };
                ChatModelChange::Effort(Some(efforts[next].clone()))
            }
            Request::CycleThinking => {
                let levels = thinking_levels(state);
                let selected = levels
                    .iter()
                    .position(|level| level.as_str() == state.display.thinking);
                let Some(next) = cycle_index(selected, levels.len(), false)
                    .filter(|_| levels.iter().any(|level| *level != ReasoningLevel::Off))
                else {
                    self.status = "Current model does not support thinking.".into();
                    return;
                };
                ChatModelChange::Thinking(levels[next])
            }
        };
        self.set_chat_model(actions, change);
        self.models.effort_alias = effort_request && self.models.saving;
        self.models.cycled = cycle_request && self.models.saving;
    }

    fn open_panel(&mut self, focus: Focus, query: &str) {
        let Some(state) = &self.models.state else {
            return;
        };
        let panel = Panel::new(state, focus, query);
        self.open_model_modal(Mode::Panel(panel), query);
        let checking = if self.models.modal.is_some()
            && self.read_model_catalog()
            && self.models.catalog.latest.is_none()
        {
            Checking::Running
        } else {
            Checking::Done
        };
        // A search query already moved the selection to its best match.
        if let (Some(modal), Some(state)) = (&mut self.models.modal, &self.models.state) {
            modal.catalog = self.models.catalog.latest.clone().flatten();
            modal.checking = checking;
            modal.select_current(state);
            if focus == Focus::List {
                modal.choose_highlighted(state);
            }
        }
        // Residency, the available models and the global default for hints
        // may have changed in another terminal since attachment.
        if self.models.modal.is_some() {
            self.check_model_jobs();
            if self.paths.is_some()
                && let Some(state) = &self.models.state
                && (side_agent_default(state).is_some()
                    || state.models.iter().any(|model| model.local.is_some()))
            {
                self.models
                    .installs
                    .queue(Action::ReadChatModels(state.session_id));
            }
        }
    }

    /// Ask the host for the curated models on a thread of its own, unless a
    /// read already runs or the host offers none. Returns whether one runs
    /// now. The thread is detached: a stat that a stalled network volume
    /// never answers keeps only that thread, never the UI or the exit.
    fn read_model_catalog(&mut self) -> bool {
        if self.models.catalog.reading.is_some() {
            return true;
        }
        if matches!(self.models.catalog.latest, Some(None)) {
            return false;
        }
        let Some(paths) = self.paths.clone() else {
            return false;
        };
        if paths.is_remote() && self.connection.is_some() {
            return false;
        }
        let Some(receiver) = inventory::start(paths, self.settings_source.clone()) else {
            return false;
        };
        self.models.catalog.reading = Some(receiver);
        self.models.catalog.started = Some(Instant::now());
        true
    }

    fn refresh_model_catalog(&mut self) {
        if self.models.catalog.reading.is_some() {
            self.models.catalog.refresh = true;
        } else {
            self.read_model_catalog();
        }
    }

    /// Stand in for the host's answer, as tests and goldens without a
    /// settings source do.
    #[cfg(test)]
    pub(super) fn set_model_catalog(&mut self, catalog: Option<ModelCatalog>) {
        self.models.catalog.latest = Some(catalog);
    }

    /// Whether the open panel waits for the host's read of the curated
    /// models, so the draw tick polls for it. A closed panel needs no
    /// answer until it opens again, so a read a stalled volume never
    /// finishes does not keep the loop awake.
    pub(super) fn model_catalog_reading(&self) -> bool {
        self.models.catalog.reading.is_some()
            && (self.models.modal.is_some()
                || self.settings.is_some()
                || self.models.installs.pending_open.is_some()
                || self.models.installs.installed_result().is_some())
    }

    /// Show the curated models the host read, in the panel when it is
    /// open, or that the first read is slow. Returns whether the screen
    /// changed.
    pub(super) fn poll_model_catalog(&mut self) -> bool {
        use oneshot::error::TryRecvError;
        let Some(receiver) = &mut self.models.catalog.reading else {
            return false;
        };
        let catalog = match receiver.try_recv() {
            Ok(catalog) => Some(catalog),
            Err(TryRecvError::Empty) => {
                let slow = self
                    .models
                    .catalog
                    .started
                    .is_some_and(|started| started.elapsed() >= SLOW_CATALOG);
                // `/model install ID` uses the previous answer rather than
                // wait for a read that a stalled volume may never finish.
                if slow && let Some(id) = self.models.installs.pending_open.clone() {
                    if self.models.catalog.latest.is_some() {
                        self.open_pending_install();
                    } else {
                        self.models.installs.pending_open = None;
                        self.status = format!(
                            "Could not check downloaded models yet; try /model install {} again.",
                            safe_text(&id)
                        );
                    }
                    return true;
                }
                return match &mut self.models.modal {
                    Some(modal) if slow && modal.checking == Checking::Running => {
                        modal.checking = Checking::Slow;
                        true
                    }
                    _ => false,
                };
            }
            // A failed read is retryable. Do not cache it as an unsupported platform.
            Err(TryRecvError::Closed) => None,
        };
        self.models.catalog.reading = None;
        self.models.catalog.started = None;
        if std::mem::take(&mut self.models.catalog.refresh) && self.read_model_catalog() {
            return true;
        }
        self.models.catalog.latest = catalog;
        let latest = self.models.catalog.latest.clone().flatten();
        if let (Some(modal), Some(state)) = (&mut self.models.modal, &self.models.state)
            && matches!(modal.mode, Mode::Panel(_))
        {
            modal.set_catalog(state, latest);
            if self.models.catalog.latest.is_none() {
                modal.checking = Checking::Slow;
            }
        }
        // `/model install ID` waited for this read.
        self.open_pending_install();
        true
    }

    /// Enter on a curated model the panel cannot apply or install: what
    /// installs it or switches to it, with the command copied when there is
    /// one, and `state`, such as an older service's, after it. The copy goes
    /// to the worker with the next requests, and a flash reports how it went.
    fn catalog_notice(&mut self, row: CatalogRow, state: Option<String>) {
        self.models.modal = None;
        self.status.clear();
        if self.remote_model_host() {
            let mut notice = row.remote_detail();
            if state.is_some() {
                notice.push_str(" Update Quip on the remote host to use downloads here.");
            }
            self.notice(safe_text(&notice));
            return;
        }
        if let Some(command) = row.command() {
            self.models.installs.copy_command = Some(command.to_owned());
        }
        let mut notice = row.detail();
        if let Some(state) = state {
            notice.push(' ');
            notice.push_str(&state);
        }
        self.notice(safe_text(&notice));
    }

    fn remote_model_host(&self) -> bool {
        self.paths
            .as_ref()
            .is_some_and(quip_runtime::RuntimePaths::is_remote)
    }

    fn open_model_modal(&mut self, mode: Mode, query: &str) {
        // A panel requested before the chat models arrived must not open under
        // a dialog the user opened meanwhile: the dialog stays on screen, but
        // the panel would take its keys.
        if self.delete_dialog.is_some()
            || self.restart.open()
            || self.import_prompt.is_some()
            || self.rename_dialog.is_some()
        {
            return;
        }
        let Some(state) = &self.models.state else {
            return;
        };
        self.input.menu.close();
        let mut modal = Modal {
            mode,
            allocation: None,
            remote_allocation: false,
            remote_read: None,
            remote_error: None,
            search: Editor::new(),
            selected: 0,
            navigated: false,
            catalog: None,
            checking: Checking::Done,
            installs: self.models.installs.panel_view(self.remote_model_host()),
            probe_model: self.probe.model().map(str::to_owned),
            pending_default: None,
        };
        let _ = modal.search.set_text(query);
        modal.select_current(state);
        self.models.modal = Some(modal);
        self.status.clear();
        // The context row shows whether a probe runs, which may have
        // started elsewhere.
        self.probe.check = true;
    }

    fn set_chat_model(&mut self, actions: &mpsc::Sender<Action>, change: ChatModelChange) {
        if let Some(update) = self.begin_chat_model_save(change) {
            self.models.unsent = Some(update);
            self.send_chat_model(actions);
        }
    }

    fn begin_chat_model_save(&mut self, change: ChatModelChange) -> Option<ChatModelUpdate> {
        let state = self.models.state.as_ref()?;
        let edits_context = match &change {
            ChatModelChange::Context(_) => true,
            ChatModelChange::Batch(changes) => changes
                .iter()
                .any(|item| matches!(item, ChatModelChange::Context(_))),
            _ => false,
        };
        self.models.context_before_save = edits_context.then_some(state.display.context_tokens);
        self.models.saving = true;
        self.status = "Saving chat model preferences...".into();
        Some(ChatModelUpdate {
            session_id: state.session_id,
            expected_revision: state.preferences.revision,
            change,
        })
    }

    fn send_chat_model(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        let Some(update) = self.models.unsent.take() else {
            return false;
        };
        if self
            .session
            .as_ref()
            .is_none_or(|s| s.id != update.session_id)
        {
            self.models.saving = false;
            self.models.context_before_save = None;
            self.status = "Chat changed. Model edit skipped.".into();
            return true;
        }
        // An older daemon can replace the original one while a confirmed
        // batch waits for channel space. Keep the batch atomic.
        if changes_side_agents(&update.change)
            && self.models.state().and_then(side_agent_default).is_none()
        {
            self.chat_models_update(
                update.session_id,
                None,
                Some(update.change),
                Some("This daemon cannot save side-agent hints. No chat changes were sent.".into()),
            );
            return true;
        }
        match actions.try_reserve() {
            Ok(slot) => slot.send(Action::SetChatModels(update)),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.models.unsent = Some(update);
                return false;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => self.chat_models_update(
                update.session_id,
                None,
                Some(update.change),
                Some("Chat model changes could not be sent.".into()),
            ),
        }
        true
    }

    /// Preferences have their own revision and acknowledgment. A turn or
    /// steering receipt can still be pending when the next model is chosen.
    /// Serialize preference saves and keep them pinned to the attached chat.
    pub(super) fn chat_change_pending(&self) -> bool {
        self.model_changes_pending() || self.switching
    }

    pub(super) fn model_changes_pending(&self) -> bool {
        self.models.saving || self.models.requested.is_some()
    }

    /// Sets the chat's level or effort, `change`, without a status of its
    /// own, as a level `/settings` saves for the chat's model applies, and
    /// says whether it sent the change. A change already waiting for its
    /// receipt keeps the chat's level; the saved level still applies to the
    /// chats that follow it.
    pub(super) fn set_chat_thinking_quietly(
        &mut self,
        actions: &mpsc::Sender<Action>,
        change: ChatModelChange,
    ) -> bool {
        if self.chat_change_pending() {
            return false;
        }
        let status = self.status.clone();
        self.set_chat_model(actions, change);
        if self.models.saving {
            self.status = status;
            self.models.quiet = true;
        }
        self.models.saving
    }

    /// Ctrl+S in the thinking selector: sets the chat's level at once, as
    /// Enter does, and opens `/settings` on the default thinking level with
    /// that level selected, so the panel's save stays the only writer of
    /// `[thinking].default`. A Claude or Codex model's effort, which that
    /// default does not reach, goes as `ChatModelChange::Effort` and opens
    /// the model's own page of the thinking level per model instead. When
    /// `/settings` cannot open, the selector stays until the receipt, and
    /// the status says why, then adds the chat's level once the receipt is
    /// in.
    fn set_default_thinking(&mut self, actions: &mpsc::Sender<Action>, change: ChatModelChange) {
        let opened = match &change {
            ChatModelChange::Thinking(level) => self.open_default_thinking((*level).into()),
            ChatModelChange::Effort(Some(effort)) => {
                let model = self.models.state().map(|state| state.display.model.clone());
                model.is_some_and(|model| self.open_model_effort(&model, effort))
            }
            _ => false,
        };
        let refused = (!opened).then(|| std::mem::take(&mut self.status));
        self.set_chat_model(actions, change);
        if let Some(reason) = refused
            && self.models.saving
        {
            self.status = reason.clone();
            self.models.default_refused = Some(reason);
        }
    }

    pub(super) fn chat_models_update(
        &mut self,
        session_id: SessionId,
        state: Option<Box<ChatModelState>>,
        change: Option<ChatModelChange>,
        error: Option<String>,
    ) {
        if !self
            .session
            .as_ref()
            .is_some_and(|session| session.id == session_id)
        {
            return;
        }
        // The launch default is only a preview. Never reuse it when a
        // later attach resets the picker, or when this read failed.
        self.show_default_model = false;
        let was_saving = self.models.saving;
        // A refresh can overtake a delayed reply. Settle the save, but
        // always resolve the next command using the newest known revision.
        let state = state.filter(|next| {
            self.models
                .state
                .as_ref()
                .is_none_or(|current| next.preferences.revision >= current.preferences.revision)
        });
        // The first state since the chat was attached, as at startup.
        let attached = self.models.state.is_none();
        let previous = state.and_then(|state| self.models.state.replace(state));
        if let (Some(old), Some(new)) = (&previous, self.models.profile())
            && (old.display.model != new.model
                || old.display.thinking != new.thinking
                || old.display.context_tokens != new.context_tokens)
        {
            self.totals.reset_speed();
        }
        self.models.read_failed = self.models.state.is_none();
        if let (Some(modal), Some(state)) = (&mut self.models.modal, &self.models.state) {
            modal.update(
                previous.as_deref().unwrap_or(state),
                state,
                change.as_ref(),
                (was_saving, error.is_some()),
            );
        }
        // Only an acknowledgment settles the pending wording; a refresh from
        // another client can arrive first.
        let effort_alias = change.is_some() && std::mem::take(&mut self.models.effort_alias);
        let cycled = change.is_some() && std::mem::take(&mut self.models.cycled);
        let quiet = change.is_some() && std::mem::take(&mut self.models.quiet);
        let refused = change
            .as_ref()
            .and_then(|_| self.models.default_refused.take());
        let resized = if change.is_some() {
            self.models.context_before_save.take().and_then(|before| {
                let after = self.models.state.as_ref()?.display.context_tokens;
                (previous.is_some() && before != after && before > 0 && after > 0)
                    .then_some((before, after))
            })
        } else {
            None
        };
        let pending_default = if change.is_some() {
            self.models.saving = false;
            self.models
                .modal
                .as_mut()
                .and_then(|modal| modal.pending_default.take())
        } else {
            None
        };
        if let Some(error) = error {
            // A lost acknowledgment can also yield a newer revision on
            // readback. Only a daemon conflict calls for reviewing a draft.
            if change.is_some() && error.starts_with("Conflict: ") && self.models.modal.is_some() {
                // Another client saved first. Keep the drafts so the user can
                // review the refreshed values and apply again.
                self.status = match self.keymap.display(TuiSelectConfirm) {
                    "" => "Chat model settings changed in another client. No confirmation key is bound.".into(),
                    key => format!("Chat model settings changed in another client. Review and press {key} to apply."),
                };
            } else if change.is_some() || (attached && self.models.requested.is_some()) {
                self.status = safe_text(&error);
            }
            // A failed switch must never apply the next effort to the old model.
            if (change.is_some() || attached)
                && let Some(queue) = self.models.requested.take()
            {
                let count = queue.items.len();
                let noun = if count == 1 { "command" } else { "commands" };
                self.notice(format!(
                    "Skipped {count} queued model {noun}. {}",
                    safe_text(&error)
                ));
            }
            return;
        }
        self.announce_conservative_context(attached);
        let for_next_request = !quiet
            && self.is_working()
            && !matches!(
                change,
                None | Some(ChatModelChange::Scope(_) | ChatModelChange::ScopedThinking(_))
            );
        let Some(state) = &self.models.state else {
            return;
        };
        match change {
            Some(ChatModelChange::Model(_) | ChatModelChange::Batch(_)) if cycled => {
                self.models.modal = None;
                self.status = switched(state);
            }
            Some(ChatModelChange::Model(_)) => {
                self.models.modal = None;
                self.status = format!("Model: {}", safe_text(display_label(state)));
            }
            Some(ChatModelChange::Thinking(_) | ChatModelChange::Effort(_)) if quiet => {}
            Some(ChatModelChange::Thinking(_)) => {
                self.models.modal = None;
                let level = safe_text(&state.display.thinking);
                self.status = match refused {
                    Some(reason) => format!("Thinking level: {level} · {reason}"),
                    None if effort_alias => format!("Effort: {level}"),
                    None => format!("Thinking level: {level}"),
                };
            }
            Some(ChatModelChange::Effort(_)) => {
                self.models.modal = None;
                let effort = safe_text(&state.display.thinking);
                self.status = match refused {
                    Some(reason) => format!("Effort: {effort} · {reason}"),
                    None => format!("Effort: {effort}"),
                };
            }
            Some(ChatModelChange::Context(_)) => {
                self.models.modal = None;
                self.status = format!("Context ceiling: {}", context_summary(state));
            }
            Some(ChatModelChange::EncourageSideAgents(_)) => {
                self.models.modal = None;
                self.status = format!(
                    "Encourage use of side agents: {}",
                    side_agent_label(
                        state.preferences.encourage_side_agents,
                        side_agent_default(state)
                    )
                );
            }
            Some(batch @ ChatModelChange::Batch(_)) => {
                self.models.modal = None;
                self.status = format!(
                    "Model: {} · effort {} · context {}",
                    safe_text(display_label(state)),
                    safe_text(&state.display.thinking),
                    context_summary(state)
                );
                if changes_side_agents(&batch) {
                    self.status.push_str(" · side-agent hints ");
                    self.status.push_str(side_agent_label(
                        state.preferences.encourage_side_agents,
                        side_agent_default(state),
                    ));
                }
            }
            Some(ChatModelChange::Scope(_) | ChatModelChange::ScopedThinking(_)) => {
                self.status = "Model scope saved for this chat.".into();
            }
            None => {}
        }
        if for_next_request && resized.is_none() {
            self.status.push_str(" · applies on the next model request");
        }
        if let Some(model) = pending_default
            && state.display.model == model
        {
            let applied = self.status.clone();
            if !self.open_settings_model(&model) {
                self.status = format!("{applied} · {}", self.status);
            }
        }
        if let Some((before, after)) = resized {
            let timing = if for_next_request {
                " · saved for the next model request"
            } else {
                ""
            };
            let (old, new) = (context_window(before), context_window(after));
            // Decimal and binary windows can both be labelled 1M.
            let (old, new) = if old == new {
                (grouped(before), grouped(after))
            } else {
                (old, new)
            };
            self.notice(format!("Context window {old} → {new}{timing}"));
        }
    }

    /// Say once per ceiling that the daemon runs an unmeasured host's
    /// conservative automatic context, what it does to a longer chat and
    /// that `/probe` measures. A daemon that an automatic update restarted
    /// with a lower ceiling is announced at the next refresh, before the
    /// chat's next turn compacts it. A new reason for the same ceiling, which
    /// the notice does not name, is not said again.
    ///
    /// The state a chat starts or is attached with is recorded as said
    /// without a notice: the capacity banner, when it is offered, says the
    /// host is unmeasured, and the footer and `/model` show the ceiling. Only
    /// a chat already past its compaction point, which its next turn
    /// compacts, is told then.
    fn announce_conservative_context(&mut self, attached: bool) {
        let Some(state) = self.models.state.as_ref() else {
            return;
        };
        if !state.context_conservative || state.context_limit == 0 {
            // A later return to the fallback is announced again.
            self.conservative_context = None;
            return;
        }
        // The largest manual choice can exceed the active chat window.
        let limit = active_context_window(state);
        let changed = self.conservative_context != Some(limit);
        self.conservative_context = Some(limit);
        let say = if attached {
            compacts_next_turn(state, self.context_used())
        } else {
            changed
        };
        if !say {
            return;
        }
        // One row at 120 columns and two at 80. Why the daemon chose the
        // ceiling stays in `/model`, `/session` and `/settings`.
        self.notice(format!(
            "Context ceiling: {} tokens. Longer chats compact on the next turn.",
            grouped(limit)
        ));
    }

    /// A worker can free channel space without sending an update. Stop
    /// polling once the request is in flight or waiting for a dialog.
    pub(super) fn chat_model_needs_tick(&self) -> bool {
        !self.switching
            && !self.input.closing
            && (self.models.preparing.is_some()
                || self.models.unsent.is_some()
                || (!self.models.saving
                    && self.can_open_delayed_dialog()
                    && self
                        .models
                        .requested
                        .as_ref()
                        .is_some_and(|q| !q.reading || self.models.state.is_some())))
    }

    /// Drain one step per worker update or draw tick. Some actions consume a
    /// channel slot without producing an update, so a full channel needs the
    /// tick as well. A refresh alone never releases an in-flight save.
    pub(super) fn apply_requested_chat_model(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        if self.switching || self.input.closing {
            return false;
        }
        if self.models.saving {
            return self.send_chat_model(actions);
        }
        if self.models.preparing.is_some() {
            return self.poll_model_preparation(actions);
        }
        let can_open = self.can_open_delayed_dialog();
        let Some(queue) = &mut self.models.requested else {
            return false;
        };
        if self
            .session
            .as_ref()
            .is_none_or(|s| s.id != queue.session_id)
            || actions.is_closed()
        {
            self.models.requested = None;
            self.status = "Chat unavailable. Queued model commands skipped.".into();
            return true;
        }
        if !can_open || actions.capacity() == 0 {
            return false;
        }
        if self.models.state.is_none() {
            if queue.reading
                || actions
                    .try_send(Action::ReadChatModels(queue.session_id))
                    .is_err()
            {
                return false;
            }
            queue.reading = true;
            self.status = "Loading chat models...".into();
            return true;
        }
        let request = queue.items.pop_front().expect("a nonempty model queue");
        if queue.items.is_empty() {
            self.models.requested = None;
        }
        self.resolve_chat_model(actions, request);
        true
    }

    fn open_model_probe_plan(&mut self, model: String, actions: &mpsc::Sender<Action>) {
        self.probe.model_plan(model);
        self.send_probe_requests(actions);
    }

    pub(super) fn model_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        if self.allocation_key(key, actions) {
            return;
        }
        let mut key = key;
        if self.has_allocation_tab()
            && key.code == KeyCode::BackTab
            && matches!(self.models.modal.as_ref().map(|m| &m.mode), Some(Mode::Panel(p)) if p.focus == Focus::List)
            && self.keymap.first_match(order::SELECT, &key).is_none()
            && self
                .models
                .state
                .as_ref()
                .is_some_and(|state| !state.preferences.scoped_models.is_empty())
        {
            key.code = KeyCode::Tab;
        }
        let (Some(modal), Some(state)) = (&mut self.models.modal, &self.models.state) else {
            return;
        };
        let previous = modal.scope_draft().map(<[String]>::to_vec);
        if let Mode::Panel(panel) = &mut modal.mode {
            panel.held_auto = state.preferences.context_tokens.is_none()
                && self
                    .run
                    .as_ref()
                    .filter(|run| run.session_id == state.session_id)
                    .and_then(quip_types::ContextReduction::from_run)
                    .is_some_and(|offer| offer.model == state.display.model);
        }
        let panel = matches!(modal.mode, Mode::Panel(_));
        match modal.key(
            key,
            state,
            self.models.saving,
            self.models.probing,
            &self.keymap,
        ) {
            Effect::Stay => {}
            Effect::Probe(model) => self.open_model_probe_plan(model, actions),
            Effect::Close => {
                self.models.modal = None;
                if !self.models.saving {
                    self.status.clear();
                }
            }
            Effect::OpenDefault(change) => self.set_default_thinking(actions, change),
            Effect::ModelDefault(model, None) => {
                self.open_settings_model(&model);
            }
            Effect::ModelDefault(model, Some(change)) => {
                self.set_chat_model(actions, change);
                if self.models.saving
                    && let Some(modal) = &mut self.models.modal
                {
                    modal.pending_default = Some(model);
                    self.models.effort_alias = true;
                }
            }
            Effect::Catalog(row) => self.catalog_enter(actions, *row),
            Effect::Download(row) => self.download_catalog_row(*row, actions),
            Effect::Remove(id) => {
                self.models.modal = None;
                self.model_remove_command(&id, actions);
            }
            Effect::Change(change) => {
                self.set_chat_model(actions, change);
                // The panel labels thinking as effort.
                self.models.effort_alias = panel && self.models.saving;
                if !self.models.saving
                    && let Some(previous) = previous
                    && let Some(Modal {
                        mode: Mode::Scope { enabled },
                        ..
                    }) = &mut self.models.modal
                {
                    *enabled = previous;
                }
            }
        }
    }

    pub(super) fn model_rows(
        &self,
        width: u16,
        height: u16,
    ) -> Option<(Vec<Line<'static>>, (u16, u16))> {
        let modal = self.models.modal.as_ref()?;
        let state = self.models.state.as_ref()?;
        if self.settings.as_ref().is_some_and(|modal| modal.allocation) {
            return None;
        }
        if modal.remote_allocation {
            return Some((self.remote_allocation_rows(width), (0, 0)));
        }
        Some(modal.rows(
            state,
            width,
            height,
            PanelOptions {
                probing: self.models.probing,
                memory: self.models.memory,
                allocation: self.has_allocation_tab(),
            },
            &self.keymap,
        ))
    }

    pub(super) fn choosing_effort(&self) -> bool {
        matches!(self.models.modal.as_ref().map(|modal| &modal.mode),
            Some(Mode::Panel(panel)) if panel.focus != Focus::List)
    }

    pub(super) fn paste_model_search(&mut self, text: &str) {
        if self.allocation_open() || self.choosing_effort() {
            return;
        }
        if let (Some(modal), Some(state)) = (&mut self.models.modal, &self.models.state)
            && !text.contains(['\r', '\n'])
            && modal.search.insert(text).is_ok()
        {
            modal.search_changed(state);
            modal.choose_highlighted(state);
        }
    }

    pub(super) fn effective_profile(&self) -> Option<&DisplayProfile> {
        if self.show_default_model {
            self.profile.as_ref()
        } else {
            self.models.profile()
        }
    }
}

impl Panel {
    fn new(state: &ChatModelState, focus: Focus, query: &str) -> Self {
        // An unfiltered panel must open on the chat's model, even when
        // the user has excluded it from their saved cycle.
        let scope = &state.preferences.scoped_models;
        Self {
            scoped: !scope.is_empty()
                && (!query.is_empty() || scope.contains(&state.display.model)),
            focus: if focus == Focus::Effort {
                panel_controls(state, current_model(state))[0]
            } else {
                focus
            },
            direct_effort: focus == Focus::Effort,
            model: None,
            effort: state.display.thinking.clone(),
            effort_changed: false,
            context: None,
            held_auto: false,
            side_agents: None,
        }
    }

    fn back_to_models(&mut self) {
        self.focus = Focus::List;
        self.effort_changed = false;
        self.context = None;
        self.side_agents = None;
    }

    /// Follow values saved elsewhere unless the user already edited them.
    fn refresh(&mut self, previous: &ChatModelState, state: &ChatModelState, saving: bool) {
        let previous_target = self.target(previous);
        if state.preferences.scoped_models.is_empty() {
            self.scoped = false;
        }
        // Search can hide a model after the catalog changes. Only the
        // daemon's list and the selected scope determine availability.
        let available = |id: &String| {
            (!self.scoped || state.preferences.scoped_models.contains(id))
                && state.models.iter().any(|model| model.id == *id)
        };
        if let Some(id) = &self.model {
            if !available(id) {
                // The fallback to the active model was not a user choice.
                // Never carry the unavailable model's effort over to it.
                self.effort_changed = false;
                self.model = None;
            } else if *id == state.display.model {
                self.model = None;
            }
        }
        // If the target changes while choosing a level, require a new
        // selection. Never let another terminal redirect an edit silently.
        // Only /effort follows the active model into a visible save retry.
        let changed =
            previous_target.map(|model| &model.id) != self.target(state).map(|model| &model.id);
        if changed && self.focus != Focus::List {
            self.context = None;
            if !self.direct_effort {
                self.back_to_models();
                return;
            }
            // A passive refresh can race ahead of the conflict receipt.
            self.effort_changed &= saving;
        }
        if self.focus != Focus::List {
            let controls = panel_controls(state, self.target(state));
            if !controls.contains(&Focus::Context) {
                self.context = None;
            }
            if !controls.contains(&Focus::SideAgents) {
                self.side_agents = None;
            }
            if !controls.contains(&self.focus) {
                self.focus = controls[0];
            }
        }
        // A local level must not turn into a provider effort on retry.
        if self.effort_changed {
            self.effort_changed =
                previous_target
                    .zip(self.target(state))
                    .is_some_and(|(old, new)| {
                        old.provider == new.provider
                            && old.external.as_ref().map(|m| m.provider_id)
                                == new.external.as_ref().map(|m| m.provider_id)
                    });
        }
    }

    /// The model the effort and context rows apply to and Enter saves.
    fn target<'a>(&self, state: &'a ChatModelState) -> Option<&'a ChatModel> {
        self.model
            .as_ref()
            .and_then(|id| state.models.iter().find(|model| model.id == *id))
            .or_else(|| current_model(state))
    }

    /// The effort shown for `model`: the user's draft clamped to what it
    /// offers, or what the daemon would choose after switching to it.
    fn effort_for(&self, state: &ChatModelState, model: &ChatModel) -> Option<String> {
        if self.effort_changed {
            clamp_effort(&self.effort, model)
        } else {
            resolved_effort(state, model)
        }
    }

    fn side_agent_choice(&self, state: &ChatModelState) -> Option<bool> {
        self.side_agents
            .unwrap_or(state.preferences.encourage_side_agents)
    }

    fn step_side_agents(&mut self, state: &ChatModelState, forward: bool) {
        let current = self.side_agent_choice(state);
        let next = match (current, forward) {
            (None, true) | (Some(false), false) => Some(true),
            (Some(true), true) | (None, false) => Some(false),
            (Some(true), false) | (Some(false), true) => None,
        };
        self.side_agents = Some(next);
    }

    fn step_effort(&mut self, state: &ChatModelState, model: Option<&ChatModel>, forward: bool) {
        let Some(model) = model else {
            return;
        };
        let options = effort_choices(state, model);
        let current = self.effort_for(state, model);
        let Some(index) = options
            .iter()
            .position(|option| option.id == current.as_deref())
        else {
            return;
        };
        let next = if forward {
            (index + 1).min(options.len() - 1)
        } else {
            index.saturating_sub(1)
        };
        if next != index {
            if let Some(id) = options[next].id {
                self.effort = id.to_owned();
                self.effort_changed = true;
            } else {
                self.effort.clear();
                self.effort_changed = false;
            }
        }
    }

    /// The ceiling the slider shows for `model`: the draft for it, else the
    /// chat's current one.
    fn context_tokens(&self, view: &ContextView, model: Option<&ChatModel>) -> u64 {
        self.context
            .as_ref()
            .filter(|(id, _)| model.is_some_and(|model| model.id == *id))
            .map_or(view.current, |(_, tokens)| {
                view.resolve_draft(*tokens).unwrap_or(view.default)
            })
    }

    fn step_context(&mut self, state: &ChatModelState, model: Option<&ChatModel>, forward: bool) {
        let (Some(model), Some(view)) = (model, context_view(state, model)) else {
            return;
        };
        let current = self.context_tokens(&view, Some(model));
        let next = if forward {
            view.choices
                .partition_point(|&tick| tick <= current)
                .min(view.choices.len() - 1)
        } else {
            view.choices
                .partition_point(|&tick| tick < current)
                .saturating_sub(1)
        };
        if view.choices[next] != current {
            let tokens = view.choices[next];
            let requested = (tokens != view.default || view.full_available()).then_some(tokens);
            self.context = Some((model.id.clone(), requested));
        }
    }

    /// Home restores automatic sizing, even below a separate 1M choice.
    fn automatic_context(&mut self, state: &ChatModelState, model: Option<&ChatModel>) {
        // Mark the draft even when the slider already shows the default: a
        // stored request above a lowered ceiling looks the same until cleared.
        if let Some(model) = model
            && context_view(state, Some(model)).is_some()
        {
            self.context = Some((model.id.clone(), None));
        }
    }

    /// Switching models must not silently turn a dedicated pin into an
    /// ordinary ceiling. The user confirms the replacement on the slider.
    fn replaces_full_pin(&self, state: &ChatModelState) -> bool {
        state.preferences.context_tokens == Some(FULL_CONTEXT_TOKENS)
            && self.target(state).is_some_and(|model| {
                model.id != state.display.model
                    && context_view(state, Some(model))
                        .is_some_and(|view| !view.external && !view.full_available())
            })
    }

    /// The rows the user changed, in an order the daemon can validate: the
    /// model before the effort and context that depend on it. Untouched rows
    /// send nothing, so they keep following the daemon's defaults.
    fn changes(&self, state: &ChatModelState) -> Vec<ChatModelChange> {
        let mut changes = Vec::new();
        let Some(model) = self.target(state) else {
            return changes;
        };
        let switching = model.id != state.display.model;
        if switching {
            changes.push(ChatModelChange::Model(model.id.clone()));
        }
        // An explicit choice goes with the switch even when the user
        // returns to the previewed effort. An untouched row continues to
        // follow the daemon's defaults.
        let offered = model
            .external
            .as_ref()
            .map_or(model.thinking_levels.len(), |external| {
                external.efforts.len()
            });
        let chosen = switching && offered > 1;
        if self.effort_changed
            && let Some(effort) = clamp_effort(&self.effort, model)
            && (chosen || Some(&effort) != resolved_effort(state, model).as_ref())
        {
            if model.external.is_some() {
                changes.push(ChatModelChange::Effort(Some(effort)));
            } else if let Some(level) = parse_level(&effort) {
                changes.push(ChatModelChange::Thinking(level));
            }
        }
        if let Some(view) = context_view(state, Some(model))
            && let Some((id, requested)) = &self.context
            && *id == model.id
        {
            let requested = view.resolve_draft(*requested);
            let stored = if view.external {
                state.preferences.context_by_model.get(&model.id).copied()
            } else {
                state.preferences.context_tokens
            };
            // An explicit Home or return to Auto can accept the new
            // default after the user dismissed the reduction question.
            let accept_auto = (self.held_auto || view.current > view.default)
                && !switching
                && model.local.is_some()
                && requested.is_none();
            if requested != stored || accept_auto {
                changes.push(ChatModelChange::Context(requested));
            }
        }
        if side_agent_default(state).is_some()
            && let Some(choice) = self.side_agents
            && choice != state.preferences.encourage_side_agents
        {
            changes.push(ChatModelChange::EncourageSideAgents(choice));
        }
        changes
    }
}

/// A model's context slider (EP §6.4).
struct ContextView {
    /// Ascending; the last is the largest ceiling.
    choices: Vec<u64>,
    /// The position Home selects and `Context(None)` means: the model's
    /// default for an external model, the ordinary window for a local one.
    default: u64,
    external: bool,
    full_requested: bool,
    /// The default of a 1M Claude model is labelled `(Recommended)` (§19 D2).
    recommended: bool,
    reason: String,
    /// The chat's ceiling on this model.
    current: u64,
}

impl ContextView {
    fn maximum(&self) -> u64 {
        self.choices.last().copied().unwrap_or(self.default)
    }

    fn full_available(&self) -> bool {
        !self.external && self.choices.contains(&FULL_CONTEXT_TOKENS)
    }

    /// A refresh can move the ticks under an edit. Preview and submit the
    /// same choice, leaving saved ceilings between ticks untouched.
    fn resolve_draft(&self, requested: Option<u64>) -> Option<u64> {
        let requested = requested?;
        // A dedicated window remains explicit only while it is offered.
        if self.full_available() && requested == FULL_CONTEXT_TOKENS {
            return Some(requested);
        }
        let index = self.choices.partition_point(|&tick| tick <= requested);
        let tokens = self.choices[index.saturating_sub(1)];
        (tokens != self.default).then_some(tokens)
    }

    fn label(&self, tokens: u64) -> String {
        if self.external {
            let suffix = match (tokens == self.default, self.recommended) {
                (true, true) => " (Recommended)",
                (true, false) => " (default)",
                (false, _) => "",
            };
            format!("{}{suffix}", context_window(tokens))
        } else {
            let max = if self.full_requested && tokens == FULL_CONTEXT_TOKENS {
                " (pinned)"
            } else if tokens == self.maximum() {
                " (max)"
            } else if tokens == self.default {
                " (auto)"
            } else {
                ""
            };
            format!("{}{max}", context_window(tokens))
        }
    }
}

/// The slider for `model`: an external model's own choices, and for a local
/// model its own choices or, from an older daemon, the chat's.
fn context_view(state: &ChatModelState, model: Option<&ChatModel>) -> Option<ContextView> {
    let own = model
        .and_then(|model| model.context.as_ref())
        .filter(|context| !context.choices.is_empty());
    if let Some(model) = model
        && let Some(external) = &model.external
    {
        let context = own?;
        let largest = *context.choices.last()?;
        return Some(ContextView {
            choices: context.choices.clone(),
            default: context.default,
            external: true,
            full_requested: false,
            recommended: external.provider_id == ExternalProviderId::Claude
                && largest >= ONE_MILLION
                && context.default < largest,
            reason: context.reason.clone(),
            current: context.effective(state.preferences.context_by_model.get(&model.id).copied()),
        });
    }
    let (choices, reason) = match own {
        Some(context) => (context.choices.clone(), context.reason.clone()),
        None if state.context_limit > 0 => {
            (state.context_choices.clone(), state.context_reason.clone())
        }
        None => return None,
    };
    let last = *choices.last()?;
    let default = own.map_or(last, |context| context.default);
    let current = match state.preferences.context_tokens {
        _ if model.is_some_and(|model| model.id == state.display.model) => {
            state.display.context_tokens
        }
        None => default,
        // A saved ceiling can fall between ticks after a change in
        // capacity. Preserve the exact request up to the ordinary maximum.
        Some(FULL_CONTEXT_TOKENS) => FULL_CONTEXT_TOKENS.min(last),
        Some(requested) => requested.min(
            choices
                .iter()
                .rev()
                .copied()
                .find(|&choice| choice != FULL_CONTEXT_TOKENS)
                .unwrap_or(default)
                .max(default),
        ),
    };
    Some(ContextView {
        choices,
        default,
        external: false,
        full_requested: state.preferences.context_tokens == Some(FULL_CONTEXT_TOKENS),
        recommended: false,
        reason,
        current,
    })
}

/// 1,000,000 tokens, the window that earns a `(Recommended)` default.
const ONE_MILLION: u64 = 1_000_000;

impl Modal {
    pub(super) fn input_editor(&self) -> (&Editor, &'static str) {
        let kind = match self.mode {
            Mode::Panel(_) => "model-search",
            Mode::Thinking => "thinking-search",
            Mode::Scope { .. } => "scope-search",
        };
        (&self.search, kind)
    }

    fn scope_draft(&self) -> Option<&[String]> {
        match &self.mode {
            Mode::Scope { enabled } => Some(enabled),
            _ => None,
        }
    }

    fn select_current(&mut self, state: &ChatModelState) {
        let items = self.items(state);
        self.selected = if self.search.is_empty() {
            items
                .iter()
                .position(|item| match item.change() {
                    Some(ChatModelChange::Model(id)) => id == &state.display.model,
                    Some(ChatModelChange::Thinking(level)) => {
                        level.as_str() == state.display.thinking
                    }
                    Some(ChatModelChange::Effort(effort)) => {
                        effort.as_deref() == Some(state.display.thinking.as_str())
                    }
                    Some(
                        ChatModelChange::Scope(_)
                        | ChatModelChange::ScopedThinking(_)
                        | ChatModelChange::Context(_)
                        | ChatModelChange::EncourageSideAgents(_)
                        | ChatModelChange::Batch(_),
                    )
                    | None => false,
                })
                .unwrap_or(0)
        } else {
            best_match(&items, &search_words(self.search.text()))
        };
    }

    fn search_changed(&mut self, state: &ChatModelState) {
        self.navigated = false;
        let items = self.items(state);
        if self.search.is_empty() {
            self.selected = self.selected.min(items.len().saturating_sub(1));
        } else {
            self.selected = best_match(&items, &search_words(self.search.text()));
        }
    }

    /// Follow a refresh of the chat's models, keeping the selected catalog
    /// row by ID even when the daemon has just started serving it.
    fn update(
        &mut self,
        previous: &ChatModelState,
        state: &ChatModelState,
        change: Option<&ChatModelChange>,
        (saving, failed): (bool, bool),
    ) {
        let catalog_row = self.highlighted_catalog(previous).map(|row| row.id);
        if (failed || (!saving && change.is_none()))
            && let Mode::Scope { enabled } = &mut self.mode
        {
            *enabled = scope_selection(state);
        }
        if let Mode::Panel(panel) = &mut self.mode {
            panel.refresh(previous, state, saving);
            // Reveal the active model when another terminal narrows its
            // cycle. An empty search result has no target of its own and
            // must stay scoped until the user changes the filter.
            if panel.scoped
                && panel.model.is_none()
                && (self.search.is_empty() || panel.focus != Focus::List)
                && !state
                    .preferences
                    .scoped_models
                    .contains(&state.display.model)
            {
                panel.scoped = false;
            }
        }
        let items = self.items(state);
        self.restore_selection(state, &items, catalog_row.as_deref());
    }

    /// Keep the panel's model or curated row by ID across a refresh. When
    /// the search hides the target, the fallback index only positions the
    /// list. It must not switch the model under an effort or context draft.
    fn restore_selection(
        &mut self,
        state: &ChatModelState,
        items: &[Item],
        catalog_row: Option<&str>,
    ) {
        let target = self.panel_target(state).map(|model| &model.id);
        let catalog = catalog_row.and_then(|id| {
            items.iter().position(|item| {
                item.catalog().is_some_and(|row| row.id == id)
                    || model_id(item).is_some_and(|model| model == id)
            })
        });
        self.selected = catalog
            .or_else(|| {
                target.and_then(|id| items.iter().position(|item| model_id(item) == Some(id)))
            })
            .unwrap_or_else(|| self.selected.min(items.len().saturating_sub(1)));
        // A catalog row can become selectable when the daemon publishes
        // a new generation. Its effort and context must follow it too.
        if catalog.is_some() && model_id(&items[self.selected]).is_some() {
            self.choose_highlighted(state);
        }
    }

    /// The model ID at the selected list row.
    fn highlighted_id(&self, state: &ChatModelState) -> Option<String> {
        self.items(state)
            .get(self.selected)
            .and_then(model_id)
            .cloned()
    }

    /// Record the selected row as the panel's model choice. Choosing the
    /// chat's own model returns the panel to following it.
    fn choose_highlighted(&mut self, state: &ChatModelState) {
        let id = self.highlighted_id(state);
        if let Mode::Panel(panel) = &mut self.mode {
            panel.model = id.filter(|id| *id != state.display.model);
        }
    }

    /// The model the panel's effort and context rows apply to.
    fn panel_target<'a>(&self, state: &'a ChatModelState) -> Option<&'a ChatModel> {
        match &self.mode {
            Mode::Panel(panel) => panel.target(state),
            _ => None,
        }
    }

    /// Only a selectable managed model can become the local default.
    /// The highlighted row may instead be a provider, a pending download,
    /// or absent because the search has no matches.
    fn default_target<'a>(&self, state: &'a ChatModelState) -> Option<&'a ChatModel> {
        let target = self.panel_target(state)?;
        if self.installs.remote
            || target.external.is_some()
            || target.provider == INFERENCE_SERVER
            || self.highlighted_id(state).as_deref() != Some(&target.id)
        {
            return None;
        }
        match &self.catalog {
            Some(ModelCatalog::Managed(models))
                if matches!(
                    models.switch,
                    ModelSwitch::Settings | ModelSwitch::SettingsNextTurn
                ) && models.models.iter().any(|row| row.id == target.id) =>
            {
                Some(target)
            }
            None if target.local.is_some() => Some(target),
            _ => None,
        }
    }

    fn is_saved_default(&self, model: Option<&ChatModel>) -> bool {
        model.is_some_and(|model| {
            model.external.is_none()
                && model.provider != INFERENCE_SERVER
                && self.catalog.as_ref().and_then(configured_model) == Some(model.id.as_str())
        })
    }

    /// The daemon can still measure the previous default after a hot save.
    fn probe_targets(&self, model: Option<&ChatModel>) -> bool {
        !self.installs.remote
            && self.is_saved_default(model)
            && self.probe_model.as_deref() == model.map(|model| model.id.as_str())
    }

    /// The curated model the panel's list highlights, when the list has
    /// focus and the daemon does not serve it.
    fn highlighted_catalog(&self, state: &ChatModelState) -> Option<CatalogRow> {
        match &self.mode {
            Mode::Panel(panel) if panel.focus == Focus::List => self
                .items(state)
                .get(self.selected)
                .and_then(Item::catalog)
                .cloned(),
            _ => None,
        }
    }

    /// Rerank a pending search when we learn the configured default.
    /// Keep a selection the user has already moved to or started editing.
    fn set_catalog(&mut self, state: &ChatModelState, catalog: Option<ModelCatalog>) {
        let highlighted = self.highlighted_catalog(state);
        self.catalog = catalog;
        self.checking = Checking::Done;
        if !self.search.is_empty()
            && !self.navigated
            && matches!(&self.mode, Mode::Panel(panel) if panel.focus == Focus::List)
        {
            self.search_changed(state);
            self.choose_highlighted(state);
            return;
        }
        let items = self.items(state);
        self.restore_selection(
            state,
            &items,
            highlighted.as_ref().map(|row| row.id.as_str()),
        );
    }

    /// The line under the list instead of the Available section: an
    /// external endpoint's, or the first read still running.
    fn catalog_note(&self, state: &ChatModelState) -> Option<&'static str> {
        if matches!(&self.mode, Mode::Panel(panel) if panel.scoped) {
            return None;
        }
        match (&self.catalog, self.checking) {
            (Some(catalog), _) if external_endpoint(state, catalog) => {
                Some("Models are managed by your inference server.")
            }
            (None, Checking::Running) => Some("Checking downloaded models…"),
            (None, Checking::Slow) => Some("Could not check downloaded models yet."),
            _ => None,
        }
    }

    /// The rows the search keeps, ranked by the slash menu's fuzzy matcher:
    /// the sections keep their order, best match first within each.
    fn items(&self, state: &ChatModelState) -> Vec<Item> {
        let mut items: Vec<_> = match &self.mode {
            Mode::Panel(panel)
                if !panel.scoped
                    && (self.catalog.is_some()
                        || state.models.iter().any(|model| model.local.is_some())) =>
            {
                sectioned_items(state, self.catalog.as_ref(), &self.installs)
            }
            Mode::Panel(panel) => model_pool(state, panel.scoped)
                .into_iter()
                .map(|model| model_item(model, model.id == state.display.model, Section::Plain))
                .collect(),
            Mode::Scope { enabled } => enabled
                .iter()
                .filter_map(|id| state.models.iter().find(|model| model.id == *id))
                .chain(
                    state
                        .models
                        .iter()
                        .filter(|model| !enabled.contains(&model.id)),
                )
                .map(|model| model_item(model, enabled.contains(&model.id), Section::Plain))
                .collect(),
            Mode::Thinking
                if current_model(state).is_some_and(|model| model.external.is_some()) =>
            {
                current_model(state)
                    .and_then(|model| model.external.as_ref())
                    .map(|external| external.efforts.as_slice())
                    .unwrap_or_default()
                    .iter()
                    .map(|effort| Item {
                        value: Value::Change(ChatModelChange::Effort(Some(effort.id.clone()))),
                        label: effort.label.clone(),
                        description: effort.description.clone(),
                        marked: effort.id == state.display.thinking,
                        search: format!("{} {}", effort.id, effort.description).to_lowercase(),
                        section: Section::Plain,
                        score: 0.0,
                    })
                    .collect()
            }
            Mode::Thinking => thinking_levels(state)
                .iter()
                .map(|level| {
                    // Upstream marks the global default, which the daemon reports.
                    let mut description = level_description(*level).to_owned();
                    if state.thinking_default.as_deref() == Some(level.as_str()) {
                        description.push_str(" · default");
                    }
                    Item {
                        value: Value::Change(ChatModelChange::Thinking(*level)),
                        label: level.as_str().into(),
                        search: format!("{} {description}", level.as_str()).to_lowercase(),
                        description,
                        marked: level.as_str() == state.display.thinking,
                        section: Section::Plain,
                        score: 0.0,
                    }
                })
                .collect(),
        };
        let words = search_words(self.search.text());
        if !words.is_empty() {
            let default = self.catalog.as_ref().and_then(configured_model);
            let query = self
                .search
                .text()
                .trim_matches(is_js_whitespace)
                .to_lowercase();
            let prefers_default = "default".starts_with(&query);
            items = items
                .into_iter()
                .filter_map(|mut item| {
                    // Only a known configured model is the default. The
                    // current chat may have selected a different one.
                    let configured = matches!(&item.value,
                        Value::Change(ChatModelChange::Model(id)) if Some(id.as_str()) == default
                    );
                    if configured {
                        item.search.push_str(" default");
                    }
                    item.score = if configured && prefers_default {
                        f64::NEG_INFINITY
                    } else {
                        search_score(&words, &item.search)?
                    };
                    Some(item)
                })
                .collect();
            // Matches stay in their sections, best first within each and
            // equals in their order; the selection starts on the best of all
            // ([`best_match`]).
            items.sort_by(|a, b| a.section.cmp(&b.section).then(a.score.total_cmp(&b.score)));
        }
        items
    }

    fn key(
        &mut self,
        key: KeyEvent,
        state: &ChatModelState,
        saving: bool,
        probing: bool,
        keymap: &Keymap,
    ) -> Effect {
        let selection = keymap.first_match(order::SELECT, &key);
        if selection == Some(TuiSelectCancel) {
            if !saving
                && let Mode::Panel(panel) = &mut self.mode
                && panel.focus != Focus::List
                && !panel.direct_effort
            {
                panel.back_to_models();
                self.choose_highlighted(state);
                return Effect::Stay;
            }
            if matches!(self.mode, Mode::Scope { .. })
                && keymap.matches(crate::keymap::Action::AppClear, &key)
                && !self.search.is_empty()
            {
                self.search.clear();
                self.search_changed(state);
                return Effect::Stay;
            }
            return Effect::Close;
        }
        if saving {
            return Effect::Stay;
        }
        if matches!(self.mode, Mode::Panel(_)) {
            return self.panel_key(key, state, probing, keymap);
        }
        let items = self.items(state);
        let count = items.len();
        let selected = self.selected.min(count.saturating_sub(1));
        match selection {
            Some(direction @ (TuiSelectUp | TuiSelectDown)) if count > 0 => {
                self.selected = if direction == TuiSelectUp {
                    (selected + count - 1) % count
                } else {
                    (selected + 1) % count
                };
                return Effect::Stay;
            }
            Some(direction @ (TuiSelectPageUp | TuiSelectPageDown)) if count > 0 => {
                self.selected = page(selected, count, direction == TuiSelectPageUp);
                return Effect::Stay;
            }
            _ => {}
        }
        // `app.thinking.save` sets the chat's level and
        // opens the default level for new chats in `/settings` on it.
        if matches!(self.mode, Mode::Thinking)
            && selection.is_none()
            && keymap.matches(AppThinkingSave, &key)
        {
            return match items.get(selected).and_then(Item::change) {
                Some(
                    change @ (ChatModelChange::Thinking(_) | ChatModelChange::Effort(Some(_))),
                ) => {
                    if self.installs.remote {
                        Effect::Change(change.clone())
                    } else {
                        Effect::OpenDefault(change.clone())
                    }
                }
                _ => Effect::Stay,
            };
        }
        // Scope edits are saved individually. Save closes the editor once
        // the current change has been acknowledged.
        let action = selection.or_else(|| keymap.first_match(order::SCOPE, &key));
        if matches!(self.mode, Mode::Scope { .. }) && action == Some(AppModelsSave) {
            return Effect::Close;
        }
        if let Mode::Scope { enabled } = &mut self.mode
            && let Some(change) = edit_scope(enabled, state, &items, selected, action)
        {
            if let Some(selected_id) = items.get(selected).and_then(model_id) {
                let reordered = self.items(state);
                self.selected = reordered
                    .iter()
                    .position(|item| model_id(item) == Some(selected_id))
                    .unwrap_or_else(|| selected.min(reordered.len().saturating_sub(1)));
            }
            return change.map_or(Effect::Stay, Effect::Change);
        }
        if selection == Some(TuiSelectConfirm) {
            return if matches!(self.mode, Mode::Scope { .. }) {
                Effect::Stay
            } else {
                items
                    .into_iter()
                    .nth(selected)
                    .and_then(|item| match item.value {
                        Value::Change(change) => Some(Effect::Change(change)),
                        Value::Catalog(_) => None,
                    })
                    .unwrap_or(Effect::Stay)
            };
        }
        self.edit_search(key, state, keymap);
        Effect::Stay
    }

    fn panel_key(
        &mut self,
        key: KeyEvent,
        state: &ChatModelState,
        probing: bool,
        keymap: &Keymap,
    ) -> Effect {
        let action = keymap
            .first_match(order::SELECT, &key)
            .or_else(|| keymap.matches(AppModelsSave, &key).then_some(AppModelsSave));
        if matches!(&self.mode, Mode::Panel(panel) if panel.focus == Focus::List) {
            return self.model_list_key(key, action, state, probing, keymap);
        }
        let plain = (key.modifiers - KeyModifiers::SHIFT).is_empty();
        let target = self.panel_target(state);
        let controls = panel_controls(state, target);
        let local_context = target.is_none_or(|model| model.external.is_none());
        let probe_target = self.probe_targets(target);
        let Mode::Panel(panel) = &mut self.mode else {
            unreachable!("panel keys require the panel");
        };
        // The GPU tab has already claimed its binding on hosts that offer it.
        let position = controls
            .iter()
            .position(|row| *row == panel.focus)
            .unwrap_or(0);
        let next = controls.get(position + 1).copied();
        match key.code {
            KeyCode::Tab | KeyCode::BackTab if plain && action.is_none() => {
                panel.focus = if key.code == KeyCode::BackTab
                    || key.modifiers.contains(KeyModifiers::SHIFT)
                {
                    controls[(position + controls.len() - 1) % controls.len()]
                } else {
                    next.unwrap_or(controls[0])
                };
            }
            // A bound confirmation on a selector takes precedence over its
            // optional arrow shortcuts, just as on the model list.
            _ if panel.focus != Focus::Context && action == Some(TuiSelectConfirm) => {
                return self.apply_panel(state, probing, false);
            }
            KeyCode::Left | KeyCode::Right
                if key.modifiers.is_empty() && panel.focus == Focus::SideAgents =>
            {
                panel.step_side_agents(state, key.code == KeyCode::Right);
            }
            KeyCode::Home if key.modifiers.is_empty() && panel.focus == Focus::SideAgents => {
                panel.side_agents = Some(None);
            }
            KeyCode::Left | KeyCode::Right
                if key.modifiers.is_empty() && panel.focus == Focus::Effort =>
            {
                panel.step_effort(state, target, key.code == KeyCode::Right);
            }
            // While a probe measures, the ceiling it will set is unknown,
            // so the context row only shows that it is probing.
            KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End
                if key.modifiers.is_empty()
                    && probing
                    && local_context
                    && panel.focus == Focus::Context => {}
            KeyCode::Left | KeyCode::Right
                if key.modifiers.is_empty() && panel.focus == Focus::Context =>
            {
                panel.step_context(state, target, key.code == KeyCode::Right);
            }
            KeyCode::End
                if key.modifiers.is_empty() && panel.focus == Focus::Context && local_context =>
            {
                if let Some(model) = target
                    && let Some(view) = context_view(state, Some(model))
                    && (view.maximum() > view.default || view.full_available())
                {
                    panel.context = Some((model.id.clone(), Some(view.maximum())));
                }
            }
            KeyCode::Home if key.modifiers.is_empty() && panel.focus == Focus::Context => {
                panel.automatic_context(state, target);
            }
            KeyCode::End
                if key.modifiers.is_empty() && panel.focus == Focus::Effort && next.is_some() =>
            {
                panel.focus = controls[position + 1];
            }
            _ if action == Some(TuiSelectUp) && panel.focus != Focus::Effort => {
                panel.focus = controls[position.saturating_sub(1)];
            }
            _ if action == Some(TuiSelectDown) && panel.focus != Focus::Effort => {
                panel.focus = next.unwrap_or(panel.focus);
            }
            _ if matches!(action, Some(TuiSelectUp | TuiSelectDown))
                && panel.focus == Focus::Effort =>
            {
                let forward = action == Some(TuiSelectDown);
                if forward
                    && let Some(next) = next
                    && target.is_none_or(|model| {
                        panel.effort_for(state, model).as_deref()
                            == effort_choices(state, model)
                                .last()
                                .and_then(|choice| choice.id)
                    })
                {
                    panel.focus = next;
                } else {
                    panel.step_effort(state, target, forward);
                }
            }
            // Probe only from the context slider. The search belongs to
            // the previous step and cannot take keys here.
            KeyCode::Char('p')
                if plain && action.is_none() && local_context && panel.focus == Focus::Context =>
            {
                if !probing
                    && probe_target
                    && let Some(model) = target
                {
                    return Effect::Probe(model.id.clone());
                }
            }
            _ if matches!(action, Some(TuiSelectConfirm | AppModelsSave)) => {
                return self.apply_panel(state, probing, action == Some(AppModelsSave));
            }
            _ => {}
        }
        Effect::Stay
    }

    fn model_list_key(
        &mut self,
        key: KeyEvent,
        action: Option<KeyAction>,
        state: &ChatModelState,
        probing: bool,
        keymap: &Keymap,
    ) -> Effect {
        let items = self.items(state);
        if action.is_none()
            && keymap.matches(AppModelsRemove, &key)
            && let Some(id) = self.removable_id(state, items.get(self.selected))
        {
            return if key.kind == crossterm::event::KeyEventKind::Press {
                Effect::Remove(id.to_owned())
            } else {
                Effect::Stay
            };
        }
        if action.is_none()
            && keymap.matches(AppModelsDownload, &key)
            && let Some(row) = items.get(self.selected).and_then(Item::catalog)
            && self.can_download(row)
        {
            return if key.kind == crossterm::event::KeyEventKind::Press {
                Effect::Download(Box::new(row.clone()))
            } else {
                Effect::Stay
            };
        }
        let count = items.len();
        let selected = self.selected.min(count.saturating_sub(1));
        let tab = action.is_none()
            && (key.modifiers - KeyModifiers::SHIFT).is_empty()
            && matches!(key.code, KeyCode::Tab | KeyCode::BackTab);
        let Mode::Panel(panel) = &mut self.mode else {
            unreachable!("model list requires the panel");
        };
        if tab && key.code == KeyCode::Tab && !state.preferences.scoped_models.is_empty() {
            panel.scoped = !panel.scoped;
            self.select_current(state);
            self.choose_highlighted(state);
            self.navigated = true;
            return Effect::Stay;
        }
        if tab || matches!(action, Some(TuiSelectConfirm | AppModelsSave)) {
            let Some(item) = items.get(self.selected) else {
                return Effect::Stay;
            };
            if let Some(row) = item.catalog() {
                return if action == Some(TuiSelectConfirm)
                    || self.installs.remote
                        && action == Some(AppModelsSave)
                        && !row.installable()
                        && !row.can_prepare()
                        && row.job.is_none()
                {
                    Effect::Catalog(Box::new(row.clone()))
                } else {
                    Effect::Stay
                };
            }
            let Some(model) =
                model_id(item).and_then(|id| state.models.iter().find(|model| model.id == *id))
            else {
                return Effect::Stay;
            };
            panel.model = (model.id != state.display.model).then(|| model.id.clone());
            if action == Some(AppModelsSave) {
                return self.apply_panel(state, probing, true);
            }
            let controls = panel_controls(state, Some(model));
            panel.focus =
                if tab && key.code == KeyCode::BackTab && controls.contains(&Focus::Context) {
                    Focus::Context
                } else {
                    controls[0]
                };
            return Effect::Stay;
        }
        self.selected = match action {
            Some(TuiSelectUp) if count > 0 => selected.checked_sub(1).unwrap_or(count - 1),
            Some(TuiSelectDown) if count > 0 => (selected + 1) % count,
            Some(TuiSelectPageUp | TuiSelectPageDown) if count > 0 => {
                page(selected, count, action == Some(TuiSelectPageUp))
            }
            _ => {
                if self.edit_search(key, state, keymap) {
                    self.choose_highlighted(state);
                }
                return Effect::Stay;
            }
        };
        self.navigated = true;
        panel.model = items
            .get(self.selected)
            .and_then(model_id)
            .filter(|id| **id != state.display.model)
            .cloned();
        Effect::Stay
    }

    fn apply_panel(&mut self, state: &ChatModelState, probing: bool, save_default: bool) -> Effect {
        // Only a managed model can also open the default picker.
        let default = save_default.then(|| self.default_target(state)).flatten();
        let Mode::Panel(panel) = &mut self.mode else {
            unreachable!("applying model choices requires the panel");
        };
        if panel.replaces_full_pin(state) {
            // Save can be invoked on the list, and the slider is hidden
            // while probing. Neither action confirms a replacement size.
            if probing || panel.focus == Focus::List {
                panel.focus = Focus::Context;
                return Effect::Stay;
            }
            if let Some(model) = panel.target(state)
                && panel.context.as_ref().is_none_or(|(id, _)| *id != model.id)
            {
                panel.context = Some((model.id.clone(), Some(FULL_CONTEXT_TOKENS)));
            }
        }
        if probing
            && panel
                .target(state)
                .is_none_or(|model| model.external.is_none())
        {
            // A probe owns the local ceiling while it runs.
            panel.context = None;
        }
        let mut changes = panel.changes(state);
        let change = match changes.len() {
            0 => None,
            1 => changes.pop(),
            _ => Some(ChatModelChange::Batch(changes)),
        };
        if let Some(model) = default {
            Effect::ModelDefault(model.id.clone(), change)
        } else {
            change.map_or(Effect::Close, Effect::Change)
        }
    }

    fn edit_search(&mut self, key: KeyEvent, state: &ChatModelState, keymap: &Keymap) -> bool {
        let previous = self.search.text().to_owned();
        dialog_key(&mut self.search, key, keymap, true);
        if self.search.text() == previous {
            return false;
        }
        self.search_changed(state);
        true
    }

    fn rows(
        &self,
        state: &ChatModelState,
        width: u16,
        height: u16,
        options: PanelOptions,
        keymap: &Keymap,
    ) -> (Vec<Line<'static>>, (u16, u16)) {
        let panel = match &self.mode {
            Mode::Panel(panel) => Some(panel),
            _ => None,
        };
        let muted = role("muted");
        let accent = role("accent");
        if let Some(panel) = panel.filter(|panel| panel.focus != Focus::List) {
            return (
                self.effort_rows(panel, state, width, height, options, keymap),
                (0, 0),
            );
        }
        let items = self.items(state);
        let highlighted = items.get(self.selected);
        let catalog = highlighted.and_then(Item::catalog);
        let (title, context, hint) = match &self.mode {
            Mode::Panel(panel) => {
                let scope_key = if options.allocation {
                    "shift+tab"
                } else {
                    "tab"
                };
                (
                    "Select Model",
                    if panel.scoped {
                        format!("Scoped models · {scope_key} to show all")
                    } else if !state.preferences.scoped_models.is_empty() {
                        format!("All models · {scope_key} for scoped models")
                    } else {
                        "Choose a model, then its reasoning effort.".into()
                    },
                    Line::styled(
                        self.model_list_hint(state, highlighted, keymap, options.allocation, width),
                        muted,
                    ),
                )
            }
            // Both lines are built from the keybindings.
            Mode::Thinking => (
                "Thinking Level",
                format!(
                    "{} cycles thinking levels in this chat",
                    keymap.display(AppThinkingCycle)
                ),
                Line::styled(
                    if self.installs.remote {
                        super::dialog::compact_selector_hint(keymap, "", "select")
                    } else {
                        format!(
                            "  {} to select · {} to set as default in /settings · {} to cancel",
                            keymap.display(TuiSelectConfirm),
                            keymap.display(AppThinkingSave),
                            keymap.display(TuiSelectCancel)
                        )
                    },
                    role("dim"),
                ),
            ),
            Mode::Scope { .. } => (
                "Scoped Models",
                format!(
                    "Choose which models {} cycles in this chat",
                    keymap.display(AppModelCycleForward)
                ),
                Line::styled(
                    format!(
                        " {} toggle · {} all · {} clear · {} provider · {}/{} reorder · {} save · {} close",
                        keymap.text(TuiSelectConfirm),
                        keymap.text(AppModelsEnableAll),
                        keymap.text(AppModelsClearAll),
                        keymap.text(AppModelsToggleProvider),
                        keymap.text(AppModelsReorderUp),
                        keymap.text(AppModelsReorderDown),
                        keymap.text(AppModelsSave),
                        keymap.text(TuiSelectCancel)
                    ),
                    muted,
                ),
            ),
        };
        let view = self.search.display(width.saturating_sub(3).max(1), 1);
        let mut rows = vec![
            Line::raw(""),
            if options.allocation {
                allocation::header(width, false, keymap).0
            } else {
                Line::styled(format!(" {title}"), accent)
            },
            Line::styled(format!(" {context}"), muted),
            Line::raw(format!(
                "> {}",
                view.lines.first().map(String::as_str).unwrap_or_default()
            )),
            Line::raw(""),
        ];
        let cursor = (view.cursor.0.saturating_add(2), 3);
        let note = self.catalog_note(state);
        let chrome = if panel.is_some() {
            PANEL_CHROME_ROWS + u16::from(note.is_some())
        } else {
            10
        };
        let mut limit = usize::from(height.saturating_sub(chrome)).clamp(1, VISIBLE_ITEMS);
        let mut lines = list_lines(&items);
        // On a short terminal trade the blank lines beside the list for
        // headers, so Installed, providers and Available are still distinct.
        let compact = panel.is_some_and(|panel| !panel.scoped)
            && items.iter().any(|item| item.section == Section::Installed)
            && limit < VISIBLE_ITEMS
            && lines.len() > limit;
        if compact {
            rows.pop();
            limit = (limit + 2).min(VISIBLE_ITEMS);
        }
        let total = items.len();
        let selected = self.selected.min(total.saturating_sub(1));
        let marked = Some(selected);
        // If the headers alone would force a scroll even now, prefer
        // showing every model. Their descriptions still identify them.
        if lines.len() > limit && items.len() <= limit {
            lines.retain(|line| matches!(line, ListLine::Item(_)));
        }
        let at = lines
            .iter()
            .position(|line| matches!(line, ListLine::Item(index) if *index == selected))
            .unwrap_or(0);
        let start = at
            .saturating_sub(limit / 2)
            .min(lines.len().saturating_sub(limit));
        let mut window = &lines[start..lines.len().min(start + limit)];
        // A header whose rows are all below the window says nothing.
        if let [rest @ .., ListLine::Header(_)] = window {
            window = rest;
        }
        for line in window {
            let index = match line {
                ListLine::Header(header) => {
                    rows.push(Line::styled(
                        format!("  {}", safe_text(header)),
                        muted.add_modifier(Modifier::BOLD),
                    ));
                    continue;
                }
                ListLine::Item(index) => *index,
            };
            let item = &items[index];
            let select = if marked == Some(index) {
                Span::styled("→ ", accent)
            } else {
                Span::raw("  ")
            };
            let mark = if item.marked { "✓ " } else { "  " };
            let mark = Span::styled(mark, accent);
            let short = item
                .catalog()
                .map(|row| &row.id)
                .or_else(|| model_id(item).filter(|_| item.section == Section::Installed));
            let label = if item.label.width() + 4 > usize::from(width) {
                short
                    .filter(|id| id.width() < item.label.width())
                    .unwrap_or(&item.label)
            } else {
                &item.label
            };
            // Hide the secondary command ID first. Size, progress and license
            // stay next to the full model name whenever there is room.
            let description = short
                .filter(|_| item.label.width() + item.description.width() + 6 > usize::from(width))
                .and_then(|id| {
                    let tail = item.description.strip_prefix(id)?;
                    tail.strip_prefix(" · ").or_else(|| tail.strip_prefix("  "))
                })
                .unwrap_or(&item.description);
            // Drop a whole optional suffix rather than cutting a license
            // or load estimate in half on an 80-column terminal.
            let room = usize::from(width).saturating_sub(label.width() + 6);
            let description = if description.width() > room {
                description
                    .strip_suffix(" (about 20 s)")
                    .or_else(|| {
                        let license = item.catalog()?.install.license.as_deref()?;
                        description.strip_suffix(license)?.strip_suffix(" · ")
                    })
                    .unwrap_or(description)
            } else {
                description
            };
            rows.push(Line::from(vec![
                select,
                mark,
                Span::styled(
                    safe_text(label),
                    if marked == Some(index) {
                        accent
                    } else {
                        role("text")
                    },
                ),
                Span::styled(format!("  {}", safe_text(description)), muted),
            ]));
        }
        if total == 0 {
            rows.push(Line::styled("  No matches", muted));
        } else if lines.len() > limit {
            rows.push(Line::styled(format!("  ({}/{total})", selected + 1), muted));
        }
        if let Some(note) = note {
            rows.push(Line::styled(format!("  {note}"), muted));
        }
        if let Mode::Scope { enabled } = &self.mode
            && enabled.is_empty()
        {
            rows.push(Line::styled(
                "  An empty scope cycles all available models.",
                muted,
            ));
        }
        if let Some(panel) = panel {
            let list_end = rows.len();
            rows.push(Line::raw(""));
            self.model_details(panel, state, catalog, width, &mut rows, keymap);
            if catalog.is_none() {
                rows.truncate(list_end.max(usize::from(height.saturating_sub(6))));
            }
        }
        if rows.last().is_some_and(|row| row.width() > 0) {
            rows.push(Line::raw(""));
        }
        rows.push(hint);
        (rows, cursor)
    }

    /// Plain letters still extend a live search. Moving the highlight
    /// explicitly returns keyboard focus to the matched rows.
    fn can_download(&self, row: &CatalogRow) -> bool {
        (self.search.is_empty() || self.navigated)
            && row.installable()
            && row.job.is_none()
            && row.shown_failure().is_none()
    }

    fn removable_id<'a>(&self, state: &ChatModelState, item: Option<&'a Item>) -> Option<&'a str> {
        if !self.search.is_empty() && !self.navigated {
            return None;
        }
        let item = item?;
        if let Some(row) = item.catalog() {
            return (row.state == CatalogModelState::Installed && row.job.is_none())
                .then_some(row.id.as_str());
        }
        let id = model_id(item)?;
        state
            .models
            .iter()
            .any(|model| model.id == *id && model.local.is_some() && model.external.is_none())
            .then_some(id.as_str())
    }

    fn model_list_hint(
        &self,
        state: &ChatModelState,
        highlighted: Option<&Item>,
        keymap: &Keymap,
        allocation: bool,
        width: u16,
    ) -> String {
        let catalog = highlighted.and_then(Item::catalog);
        let label = match catalog {
            None => "next",
            Some(row) if row.job.is_some() => "show progress",
            Some(row) if row.installable() && row.shown_failure().is_some() => "show result",
            Some(row) if row.installable() => "install",
            Some(row) if row.can_prepare() => "use in this chat",
            Some(_) if self.installs.remote => "host instructions",
            Some(row) if row.command().is_none() => "how to switch",
            Some(_) => "copy command",
        };
        let key = |action| effort::list_binding(keymap, action, allocation);
        let navigation = effort::navigation(&key(TuiSelectUp), &key(TuiSelectDown));
        let confirm = key(TuiSelectConfirm);
        let cancel = key(TuiSelectCancel);
        let save = key(AppModelsSave);
        let mut parts = Vec::new();
        let removable = self.removable_id(state, highlighted).is_some();
        if removable {
            let remove = key(AppModelsRemove);
            if !remove.is_empty() && remove != save {
                parts.push(format!("{remove} to remove"));
            }
        }
        if catalog.is_some_and(|row| self.can_download(row)) {
            let download = key(AppModelsDownload);
            if !download.is_empty() && download != save {
                parts.push(format!("{download} to download"));
            }
        }
        if removable && width < 85 && navigation == "↑↓" {
            parts.push(navigation);
        } else if !navigation.is_empty() {
            parts.push(format!("{navigation} navigate"));
        }
        if !confirm.is_empty() {
            parts.push(format!("{confirm} {label}"));
        }
        if !save.is_empty() && catalog.is_none() && self.default_target(state).is_some() {
            let index = if confirm.is_empty() { 0 } else { parts.len() };
            parts.insert(index, format!("{save} apply + edit default"));
        }
        if !cancel.is_empty() {
            parts.push(format!("{cancel} cancel"));
        }
        format!(" {}", parts.join(" · "))
    }

    fn model_details(
        &self,
        panel: &Panel,
        state: &ChatModelState,
        catalog: Option<&CatalogRow>,
        width: u16,
        rows: &mut Vec<Line<'static>>,
        keymap: &Keymap,
    ) {
        let width = usize::from(width);
        let muted = role("muted");
        let detail = if let Some(row) = catalog {
            Some(
                if self.installs.remote && (row.installable() || row.job.is_some()) {
                    row.remote_install_detail()
                } else if self.installs.remote {
                    row.remote_detail()
                } else if row.job.is_some() || row.installable() {
                    let key = effort::list_binding(keymap, TuiSelectConfirm, false);
                    let display = if key.is_empty() {
                        "Confirming".into()
                    } else {
                        crate::keymap::key::format_key_text(&key, keymap.platform().darwin, true)
                    };
                    row.install_detail(&display)
                } else {
                    row.detail()
                },
            )
        } else {
            panel
                .target(state)
                .filter(|model| self.highlighted_id(state).as_ref() == Some(&model.id))
                .map(|model| {
                    if picker_name(model) != model.label() {
                        let inputs = if model.images {
                            "Text and images"
                        } else {
                            "Text only"
                        };
                        // The row already shows the full name unless it is too
                        // wide. Keep the other form visible in the details.
                        let other = if model.name.width() + 4 > width {
                            &model.name
                        } else {
                            &model.id
                        };
                        return format!("{inputs} · {other}");
                    }
                    // Through the Codex pipe or the Claude-session transport the
                    // login is the CLI's own: say whose, and the plan usage it
                    // draws on once the provider reported it.
                    let login = model
                        .external
                        .as_ref()
                        .and_then(|external| {
                            state
                                .providers
                                .iter()
                                .find(|status| status.provider_id == external.provider_id)
                        })
                        .and_then(|status| status.transport.as_ref())
                        .map(|transport| format!(", {}", super::login::transport_login(transport)))
                        .unwrap_or_default();
                    let via = model
                        .external
                        .as_ref()
                        .filter(|external| !external.endpoint_label.is_empty())
                        .map(|external| format!(" via {}{login}", external.endpoint_label))
                        .unwrap_or_default();
                    format!("Model Name: {}{via}.", model.name)
                })
        };
        if let Some(detail) = detail {
            for line in wrap(&safe_text(&detail), width.saturating_sub(4).max(16)) {
                rows.push(Line::styled(format!("  {line}"), muted));
            }
        }
        // A status line under the list: an enabled provider that is
        // unusable lists no models, so say why (EP §6.2).
        for status in &state.providers {
            if status.state != ProviderState::Unavailable {
                continue;
            }
            // A CLI query still running: a short muted line, no advice.
            if status.is_checking() {
                rows.push(Line::raw(""));
                let line = format!(
                    "{}{}",
                    status.provider_id.label(),
                    super::login::checking_label(&status.code)
                );
                for line in wrap(&safe_text(&line), width.saturating_sub(4).max(16)) {
                    rows.push(Line::styled(format!("  {line}"), muted));
                }
                continue;
            }
            let mut line = format!(
                "{} unavailable: {}",
                status.provider_id.label(),
                status.guidance
            );
            if !status.guidance.contains("quip provider check") {
                line.push_str(&format!(
                    " Run `quip provider check {}`.",
                    status.provider_id.label().to_lowercase()
                ));
            }
            rows.push(Line::raw(""));
            for line in wrap(&safe_text(&line), width.saturating_sub(4).max(16)) {
                rows.push(Line::styled(format!("  {line}"), role("dim")));
            }
        }
    }
}

/// One line of the panel's list.
enum ListLine<'a> {
    Header(&'a str),
    Item(usize),
}

/// Put each section's header above its first row.
fn list_lines(items: &[Item]) -> Vec<ListLine<'_>> {
    let mut lines = Vec::new();
    let mut section = None;
    for (index, item) in items.iter().enumerate() {
        if section != Some(&item.section) {
            section = Some(&item.section);
            if let Some(header) = item.section.header() {
                lines.push(ListLine::Header(header));
            }
        }
        lines.push(ListLine::Item(index));
    }
    lines
}

fn page(selected: usize, count: usize, up: bool) -> usize {
    if up {
        selected.saturating_sub(VISIBLE_ITEMS)
    } else {
        (selected + VISIBLE_ITEMS).min(count - 1)
    }
}

/// Tick labels joined by rules, the chosen one marked. Narrow terminals show
/// a window around the choice with ellipses.
fn context_slider(view: &ContextView, tokens: u64, width: usize) -> Vec<Span<'static>> {
    // Display a retained off-grid value without submitting it as a new choice.
    let mut ticks = view.choices.clone();
    let chosen = ticks.binary_search(&tokens).unwrap_or_else(|at| {
        ticks.insert(at, tokens);
        at
    });
    slider(&ticks, chosen, width, |tokens| view.label(tokens))
}

fn slider(
    ticks: &[u64],
    chosen: usize,
    width: usize,
    label: impl Fn(u64) -> String,
) -> Vec<Span<'static>> {
    let muted = role("muted");
    let selected = role("accent").add_modifier(Modifier::BOLD);
    let last = ticks.len().saturating_sub(1);
    let labels: Vec<String> = ticks
        .iter()
        .enumerate()
        .map(|(index, tokens)| {
            let mark = if index == chosen { "●" } else { "" };
            format!("{mark}{}", label(*tokens))
        })
        .collect();
    let fits = |start: usize, end: usize| {
        let ticks: usize = labels[start..=end].iter().map(|label| label.width()).sum();
        let rules = (end - start) * 3;
        let ellipses = usize::from(start > 0) * 4 + usize::from(end < last) * 4;
        ticks + rules + ellipses <= width
    };
    let chosen = chosen.min(last);
    let (mut start, mut end) = (chosen, chosen);
    loop {
        let grown = if end < last && fits(start, end + 1) {
            end += 1;
            true
        } else {
            false
        };
        let grown = if start > 0 && fits(start - 1, end) {
            start -= 1;
            true
        } else {
            grown
        };
        if !grown {
            break;
        }
    }
    let mut spans = Vec::new();
    if start > 0 {
        spans.push(Span::styled("… ─ ", muted));
    }
    for (index, label) in labels.iter().enumerate().take(end + 1).skip(start) {
        if index > start {
            spans.push(Span::styled(" ─ ", muted));
        }
        spans.push(if index == chosen {
            Span::styled(label.clone(), selected)
        } else {
            Span::styled(label.clone(), muted)
        });
    }
    if end < last {
        spans.push(Span::styled(" ─ …", muted));
    }
    spans
}

/// `(not measured)` or `(stale: host changed)`, from the reason the
/// effective ceiling has its value, when no measurement sets it.
fn measurement_tag(reason: &str) -> Option<String> {
    if reason.contains("not measured on this host") {
        return Some("(not measured)".into());
    }
    let (_, stale) = reason.split_once("the saved measurement is for another host or profile")?;
    let changed = stale
        .strip_prefix(" (")
        .and_then(|rest| rest.split_once(')'))
        .map_or("another host or profile", |(changed, _)| changed);
    Some(format!("(stale: {changed})"))
}

/// `262,144`.
pub(super) fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && line.width() + 1 + word.width() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

fn active_context_window(state: &ChatModelState) -> u64 {
    match state.display.context_tokens {
        0 => state.context_limit,
        tokens => tokens.min(state.context_limit),
    }
}

/// Whether a chat whose last request used `used` tokens of context compacts
/// at its next turn, as the `/probe` result reckons it: past the compaction
/// point the daemon reports for the chat's window, its own ceiling within
/// the host's, or, from a daemon that reports none, past that window less
/// the agent's reserve. With automatic compaction off it does not.
fn compacts_next_turn(state: &ChatModelState, used: u64) -> bool {
    if !state.display.automatic_compaction {
        return false;
    }
    let trigger = state.display.context_policy.map_or_else(
        || compaction_trigger(active_context_window(state)),
        |policy| policy.trigger_tokens,
    );
    used > trigger
}

/// Use the same window label as the slider and the footer.
fn context_summary(state: &ChatModelState) -> String {
    let tokens = context_window(state.display.context_tokens);
    if let Some(model) = current_model(state).filter(|model| model.external.is_some()) {
        return if state.preferences.context_by_model.contains_key(&model.id) {
            tokens
        } else {
            format!("default ({tokens})")
        };
    }
    if state.preferences.context_tokens.is_some() {
        tokens
    } else if state.display.context_tokens < state.context_limit {
        format!("auto ({tokens})")
    } else {
        format!("max ({tokens})")
    }
}

fn level_rank(level: ReasoningLevel) -> u8 {
    match level {
        ReasoningLevel::Off => 0,
        ReasoningLevel::Low => 1,
        ReasoningLevel::High => 2,
        ReasoningLevel::Xhigh => 3,
    }
}

pub(super) fn level_description(level: ReasoningLevel) -> &'static str {
    match level {
        ReasoningLevel::Off => "No reasoning",
        ReasoningLevel::Low => "Light reasoning",
        ReasoningLevel::High => "Deep reasoning",
        ReasoningLevel::Xhigh => "Extra-high reasoning",
    }
}

fn parse_level(text: &str) -> Option<ReasoningLevel> {
    [
        ReasoningLevel::Off,
        ReasoningLevel::Low,
        ReasoningLevel::High,
        ReasoningLevel::Xhigh,
    ]
    .into_iter()
    .find(|level| level.as_str() == text)
}

/// The requested level if the model offers it, else the strongest offered
/// level below it, else the weakest offered level.
fn clamp_level(level: ReasoningLevel, levels: &[ReasoningLevel]) -> Option<ReasoningLevel> {
    if levels.contains(&level) {
        return Some(level);
    }
    levels
        .iter()
        .copied()
        .filter(|candidate| level_rank(*candidate) <= level_rank(level))
        .max_by_key(|candidate| level_rank(*candidate))
        .or_else(|| {
            levels
                .iter()
                .copied()
                .min_by_key(|candidate| level_rank(*candidate))
        })
}

/// The level the daemon selects for `model`: the chat's level on its
/// current model, or the level the daemon reports a switch to another model
/// gives. A daemon from before `switch_thinking` keeps the chat's saved
/// level on a model that offers it, else uses its default there, else the
/// model's first level.
fn resolved_level(state: &ChatModelState, model: &ChatModel) -> Option<ReasoningLevel> {
    let levels = &model.thinking_levels;
    let reported = if model.id == state.display.model {
        parse_level(&state.display.thinking)
    } else {
        state.switch_thinking.get(&model.id).copied()
    };
    if let Some(level) = reported.filter(|level| levels.contains(level)) {
        return Some(level);
    }
    state
        .preferences
        .thinking
        .filter(|level| levels.contains(level))
        .or_else(|| {
            state
                .default_thinking
                .filter(|level| levels.contains(level))
        })
        .or_else(|| levels.first().copied())
}

struct EffortChoice<'a> {
    id: Option<&'a str>,
    description: &'a str,
}

/// A provider can offer levels but leave its default unspecified. Keep
/// that initial choice distinct from a named effort such as Codex's `none`.
fn effort_choices<'a>(state: &ChatModelState, model: &'a ChatModel) -> Vec<EffortChoice<'a>> {
    match &model.external {
        Some(external) => {
            let mut choices = Vec::new();
            if !external.efforts.is_empty() && resolved_effort(state, model).is_none() {
                choices.push(EffortChoice {
                    id: None,
                    description: "",
                });
            }
            choices.extend(external.efforts.iter().map(|effort| EffortChoice {
                id: Some(&effort.id),
                description: &effort.description,
            }));
            choices
        }
        None => model
            .thinking_levels
            .iter()
            .map(|level| EffortChoice {
                id: Some(level.as_str()),
                description: level_description(*level),
            })
            .collect(),
    }
}

/// The thinking level an effort id stands for; Codex's `none` is `off`.
fn effort_level(effort: &str) -> Option<ThinkingLevel> {
    match effort {
        "none" => Some(ThinkingLevel::Off),
        effort => ThinkingLevel::parse(effort),
    }
}

/// `effort` on `model`: itself when offered, else clamped as a thinking
/// level is clamped (the local panel keeps its own clamp for its four levels).
fn clamp_effort(effort: &str, model: &ChatModel) -> Option<String> {
    match &model.external {
        Some(external) => {
            if external.offers_effort(effort) {
                return Some(effort.to_owned());
            }
            effort_level(effort)?
                .clamp_by(&external.efforts, |option| effort_level(&option.id))
                .map(|option| option.id.clone())
        }
        None => {
            let level = match parse_level(effort) {
                Some(level) => clamp_level(level, &model.thinking_levels),
                None => effort_level(effort)?.clamp(&model.thinking_levels),
            };
            level.map(|level| level.as_str().to_owned())
        }
    }
}

/// Keep a supported effort of the chat's own on a switch, then use the
/// saved effort reported by the daemon, then the provider default (EP §6.3).
fn resolved_effort(state: &ChatModelState, model: &ChatModel) -> Option<String> {
    let Some(external) = &model.external else {
        return resolved_level(state, model).map(|level| level.as_str().to_owned());
    };
    if model.id == state.display.model && external.offers_effort(&state.display.thinking) {
        return Some(state.display.thinking.clone());
    }
    state
        .preferences
        .effort
        .as_ref()
        .filter(|effort| external.offers_effort(effort))
        .or_else(|| {
            state
                .switch_effort
                .get(&model.id)
                .filter(|effort| external.offers_effort(effort))
        })
        .cloned()
        .or_else(|| external.default_effort.clone())
}

/// The chat's model by its row label, or its id when it is not listed.
fn display_label(state: &ChatModelState) -> &str {
    current_model(state).map_or(&state.display.model, ChatModel::label)
}

fn current_model(state: &ChatModelState) -> Option<&ChatModel> {
    state
        .models
        .iter()
        .find(|model| model.id == state.display.model)
}

/// Ctrl+P's status after the daemon applied its switch, as the reference
/// reports a cycled model: its name, else its ID, and the level when the
/// model has levels and the level is not off.
fn switched(state: &ChatModelState) -> String {
    let model = current_model(state);
    let name = model
        .map(|model| model.name.as_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(&state.display.model);
    let reasoning = model.is_some_and(|model| {
        model
            .thinking_levels
            .iter()
            .any(|level| *level != ReasoningLevel::Off)
    });
    let thinking = &state.display.thinking;
    if reasoning && thinking != "off" {
        format!(
            "Switched to {} (thinking: {})",
            safe_text(name),
            safe_text(thinking)
        )
    } else {
        format!("Switched to {}", safe_text(name))
    }
}

/// The efforts of the chat's model when it is external; empty otherwise.
fn current_efforts(state: &ChatModelState) -> Vec<String> {
    current_model(state)
        .and_then(|model| model.external.as_ref())
        .map(|external| {
            external
                .efforts
                .iter()
                .map(|effort| effort.id.clone())
                .collect()
        })
        .unwrap_or_default()
}

fn thinking_levels(state: &ChatModelState) -> &[ReasoningLevel] {
    current_model(state).map_or(&[], |model| model.thinking_levels.as_slice())
}

fn model_pool(state: &ChatModelState, scoped: bool) -> Vec<&ChatModel> {
    if scoped {
        state
            .preferences
            .scoped_models
            .iter()
            .filter_map(|id| state.models.iter().find(|model| model.id == *id))
            .collect()
    } else {
        state.models.iter().collect()
    }
}

fn cycle_index(current: Option<usize>, count: usize, backwards: bool) -> Option<usize> {
    match (current, count) {
        (_, 0) | (Some(_), 1) => None,
        (None, _) if backwards => Some(count - 1),
        (None, _) => Some(0),
        (Some(index), _) if backwards => Some((index + count - 1) % count),
        (Some(index), _) => Some((index + 1) % count),
    }
}

fn picker_name(model: &ChatModel) -> &str {
    if model.external.is_none()
        && matches!(model.provider.as_str(), "oMLX" | "llama.cpp")
        && !model.name.is_empty()
    {
        &model.name
    } else {
        model.label()
    }
}

fn model_item(model: &ChatModel, marked: bool, section: Section) -> Item {
    let label = picker_name(model);
    let name = if label != model.label() {
        model.label()
    } else if model.name == model.id || model.name == label {
        ""
    } else {
        &model.name
    };
    // A Codex model Quip may not drive is listed only on request, marked
    // (EP §5.3.4).
    let untested = if model
        .external
        .as_ref()
        .is_some_and(|external| external.untested)
    {
        "  untested"
    } else {
        ""
    };
    Item {
        value: Value::Change(ChatModelChange::Model(model.id.clone())),
        section,
        label: label.to_owned(),
        description: if name.is_empty() {
            format!("[{}]{untested}", model.provider)
        } else {
            format!("{name}  [{}]{untested}", model.provider)
        },
        marked,
        // Keep the provider first so its own models outrank a proxy
        // with the same provider embedded in a longer label.
        search: {
            let provider = &model.provider;
            let label = model.label();
            let mut text = format!("{provider} {provider}/{label} {provider} {label}");
            if !model.name.is_empty() {
                text.push(' ');
                text.push_str(&model.name);
            }
            text.to_lowercase()
        },
        score: 0.0,
    }
}

/// Whether the chat's local models come from an inference server Quip does
/// not manage: the saved settings say so, or the daemon serves one, as one
/// started with `quip daemon run --endpoint` or before saved settings apply.
fn external_endpoint(state: &ChatModelState, catalog: &ModelCatalog) -> bool {
    *catalog == ModelCatalog::ExternalEndpoint
        || state
            .models
            .iter()
            .any(|model| model.external.is_none() && model.provider == INFERENCE_SERVER)
}

fn configured_model(catalog: &ModelCatalog) -> Option<&str> {
    let ModelCatalog::Managed(curated) = catalog else {
        return None;
    };
    curated
        .models
        .iter()
        .find(|entry| entry.install.configured)
        .map(|entry| entry.id.as_str())
}

/// The panel's rows with a catalog: the daemon's local models, then the
/// downloaded curated models it does not serve, under Installed, or an
/// inference server's models under its own header; each external
/// provider's models under the provider's name; then, for a managed engine,
/// the curated models not installed under Available.
fn sectioned_items(
    state: &ChatModelState,
    catalog: Option<&ModelCatalog>,
    installs: &install::PanelView,
) -> Vec<Item> {
    let mut installed = Vec::new();
    let mut providers: Vec<String> = Vec::new();
    let mut external = Vec::new();
    for model in &state.models {
        let marked = model.id == state.display.model;
        let Some(info) = &model.external else {
            let section = if model.provider == INFERENCE_SERVER {
                Section::Server
            } else {
                Section::Installed
            };
            let mut item = model_item(model, marked, section);
            if let Some(local) = model.local {
                // Put the load notice first when space is tight.
                let mut labels = Vec::new();
                if catalog.and_then(configured_model) == Some(model.id.as_str()) {
                    labels.push("default");
                }
                if local.receipt == quip_types::LocalReceipt::Fallback {
                    labels.push("not measured");
                }
                if !local.resident {
                    labels.push(if model.images {
                        "loads on first use (about 20 s)"
                    } else {
                        "on demand"
                    });
                    item.description = format!("{} · {}", model.id, labels.join(" · "));
                } else if !labels.is_empty() {
                    item.description.push_str(" · ");
                    item.description.push_str(&labels.join(" · "));
                }
            }
            installed.push(item);
            continue;
        };
        let name = info.provider_id.label().to_owned();
        let index = match providers.iter().position(|provider| *provider == name) {
            Some(index) => index,
            None => {
                providers.push(name.clone());
                providers.len() - 1
            }
        };
        external.push(model_item(model, marked, Section::Provider(index, name)));
    }
    let mut available = Vec::new();
    if let Some(catalog @ ModelCatalog::Managed(curated)) = catalog
        && !external_endpoint(state, catalog)
    {
        let served = |id: &str| {
            state
                .models
                .iter()
                .any(|model| model.external.is_none() && model.id == id)
        };
        for model in curated.models.iter().filter(|model| !served(&model.id)) {
            let row = catalog_row(model, &curated.switch, installs);
            if row.state == CatalogModelState::Installed {
                installed.push(catalog_item(row, Section::Installed));
            } else {
                available.push(catalog_item(row, Section::Available));
            }
        }
    }
    // Local rows keep the daemon's order; the sort puts an inference
    // server's after the installed ones.
    installed.sort_by(|a, b| a.section.cmp(&b.section));
    installed.extend(external);
    installed.extend(available);
    installed
}

/// The index of the best search match, the first of equals in the order
/// shown: sections keep their order, so the best match need not come first.
///
/// A model the chat can use wins over a curated model it would first have
/// to download, unless only the curated row holds each of the search's
/// `words` as written: `qwen4` stays on the served model, while `standard` or
/// `qwen4-standard` finds the download.
fn best_match(items: &[Item], words: &[String]) -> usize {
    let best = |usable: bool| {
        items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.catalog().is_none() == usable)
            .min_by(|(_, a), (_, b)| a.score.total_cmp(&b.score))
    };
    let literal = |item: &Item| words.iter().all(|word| item.search.contains(word.as_str()));
    match (best(true), best(false)) {
        (Some((index, usable)), Some((other, catalog))) => {
            if literal(catalog) && !literal(usable) {
                other
            } else {
                index
            }
        }
        (Some((index, _)), None) | (None, Some((index, _))) => index,
        (None, None) => 0,
    }
}

/// The row of a curated model, switched to as `switch` says, with the job
/// that installs it while one runs.
fn catalog_row(
    model: &CatalogModel,
    switch: &ModelSwitch,
    installs: &install::PanelView,
) -> CatalogRow {
    CatalogRow {
        id: model.id.clone(),
        name: model.name.clone(),
        size: model.size.clone(),
        state: model.state.clone(),
        download: model.download.clone(),
        setup: model.setup.clone(),
        switch: switch.clone(),
        install: model.install.clone(),
        installs: installs.installs,
        job: installs.job(model).cloned(),
        failed: installs.failed(model).cloned(),
    }
}

/// The search's words as the slash menu's fuzzy filter splits them, at
/// whitespace and at `/`, in lowercase.
fn search_words(query: &str) -> Vec<String> {
    query
        .split(|c: char| is_js_whitespace(c) || c == '/')
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// How well `search` matches every word, lower being better, totalled as
/// the slash menu's fuzzy filter totals it; `None` when a word does not
/// match.
fn search_score(words: &[String], search: &str) -> Option<f64> {
    let mut total = 0.0;
    for word in words {
        let found = fuzzy_match(word, search);
        if !found.matches {
            return None;
        }
        total += found.score;
    }
    Some(total)
}

fn catalog_item(row: CatalogRow, section: Section) -> Item {
    // Short enough for an 80-column row: the highlighted row's detail line
    // says the rest.
    let state = match &row.state {
        _ if row.job.is_some() => row
            .job
            .as_ref()
            .map(CatalogRow::job_state)
            .unwrap_or_default(),
        _ if row.shown_failure().is_some() => "install failed".to_owned(),
        CatalogModelState::Installed => "downloaded".to_owned(),
        CatalogModelState::NotDownloaded => "not installed".to_owned(),
        CatalogModelState::Partial(present) => format!("partial {present}"),
        CatalogModelState::Unverified => "not verified".to_owned(),
        CatalogModelState::EarlierInstall => "in earlier install".to_owned(),
        CatalogModelState::Unknown(_) => "could not check".to_owned(),
    };
    let mut description = format!("{} · {} · {state}", row.id, row.size);
    if section == Section::Available
        && let Some(license) = &row.install.license
    {
        description.push_str(" · ");
        description.push_str(license);
    }
    Item {
        label: if row.name.is_empty() {
            row.id.clone()
        } else {
            row.name.clone()
        },
        search: format!("{} {}", row.id, row.name).to_lowercase(),
        description,
        marked: false,
        section,
        score: 0.0,
        value: Value::Catalog(Box::new(row)),
    }
}

/// An exact id or label, alone or after the provider (EP §6.1).
fn exact_model(query: &str, model: &ChatModel) -> bool {
    [model.id.as_str(), model.label()].into_iter().any(|name| {
        query.eq_ignore_ascii_case(name)
            || query.eq_ignore_ascii_case(&format!("{}/{name}", model.provider))
    })
}

fn scope_selection(state: &ChatModelState) -> Vec<String> {
    model_pool(state, !state.preferences.scoped_models.is_empty())
        .into_iter()
        .map(|model| model.id.clone())
        .collect()
}

fn edit_scope(
    enabled: &mut Vec<String>,
    state: &ChatModelState,
    items: &[Item],
    selected: usize,
    action: Option<KeyAction>,
) -> Option<Option<ChatModelChange>> {
    let selected_id = items.get(selected).and_then(model_id);
    let before = enabled.clone();
    match action? {
        TuiSelectConfirm => {
            let id = selected_id?;
            if enabled.contains(id) {
                enabled.retain(|value| value != id);
            } else {
                enabled.push(id.clone());
            }
        }
        AppModelsEnableAll => {
            for id in items.iter().filter_map(model_id) {
                if !enabled.contains(id) {
                    enabled.push(id.clone());
                }
            }
        }
        AppModelsClearAll => {
            enabled.retain(|id| !items.iter().any(|item| model_id(item) == Some(id)))
        }
        AppModelsToggleProvider => {
            let id = selected_id?;
            let provider = &state.models.iter().find(|model| model.id == *id)?.provider;
            let ids: Vec<_> = state
                .models
                .iter()
                .filter(|model| model.provider == *provider)
                .map(|model| &model.id)
                .collect();
            if ids.iter().all(|id| enabled.contains(id)) {
                enabled.retain(|id| !ids.contains(&id));
            } else {
                for id in ids {
                    if !enabled.contains(id) {
                        enabled.push(id.clone());
                    }
                }
            }
        }
        direction @ (AppModelsReorderUp | AppModelsReorderDown) => {
            let id = selected_id?;
            let index = enabled.iter().position(|value| value == id)?;
            let next = if direction == AppModelsReorderUp {
                index.saturating_sub(1)
            } else {
                (index + 1).min(enabled.len() - 1)
            };
            enabled.swap(index, next);
        }
        _ => return None,
    }
    let changed = (*enabled != before).then(|| {
        let default_order = state.models.iter().map(|model| &model.id);
        let scope = if enabled.iter().eq(default_order) {
            Vec::new()
        } else {
            enabled.clone()
        };
        ChatModelChange::Scope(scope)
    });
    Some(changed)
}

fn model_id(item: &Item) -> Option<&String> {
    match item.change() {
        Some(ChatModelChange::Model(id)) => Some(id),
        _ => None,
    }
}

#[cfg(test)]
pub(super) mod tests;
