//! Chat-local model controls based on the upstream 1.8.0 selectors and shortcuts.
//! See ../../UPSTREAM-LICENSE for the upstream MIT notice.
//!
//! `/model` opens one panel for the model, its reasoning effort, and the
//! chat's context ceiling. `/effort` opens the same panel on the effort row.
//! `/thinking` opens the thinking selector, where Ctrl+S sets the chat's
//! level, as Enter does, and opens the default thinking level for new chats
//! in `/settings` on that level. Enter on a curated model that is not
//! installed opens the install screens of [`install`]. Ctrl+S on a managed
//! model applies the panel and opens that model in the settings picker.
//! On hosts with GPU controls, Tab opens GPU Allocation and Shift+Tab
//! switches the model list between the full catalog and the chat's scope.

use super::{App, input::dialog_key, probe::compaction_trigger, render::format_tokens};
use crate::keymap::{
    Action as KeyAction,
    Action::{
        AppModelCycleForward, AppModelsClearAll, AppModelsEnableAll, AppModelsReorderDown,
        AppModelsReorderUp, AppModelsSave, AppModelsToggleProvider, AppThinkingCycle,
        AppThinkingSave, TuiSelectCancel, TuiSelectConfirm, TuiSelectDown, TuiSelectPageDown,
        TuiSelectPageUp, TuiSelectUp,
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
pub(super) mod install;
mod inventory;
mod removal;

const VISIBLE_ITEMS: usize = 10;
/// Rows the panel draws besides its model list, plus the surrounding dock.
const PANEL_CHROME_ROWS: u16 = 19;

#[derive(Default)]
pub(super) struct Controls {
    state: Option<Box<ChatModelState>>,
    pub(super) modal: Option<Modal>,
    requested: Option<Requests>,
    /// A confirmed panel edit retains exactly the revision the user saw
    /// while it waits for a free slot on the worker channel.
    unsent: Option<ChatModelUpdate>,
    saving: bool,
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
}

#[derive(Clone, Copy)]
struct PanelOptions {
    probing: bool,
    memory: Option<quip_types::MemoryMode>,
    allocation: bool,
}

/// Drafts for the unified panel. Nothing is saved until Enter, and a row the
/// user has not changed keeps following the chat's saved value.
struct Panel {
    scoped: bool,
    focus: Focus,
    /// The model the user moved to in the list when it differs from the
    /// chat's model. `None` follows the chat's model, including a switch
    /// saved by another client while the panel is open.
    model: Option<String>,
    /// The effort or level the user moved to, which applies to every model
    /// clamped to what it offers.
    effort: String,
    effort_changed: bool,
    /// The ceiling the user moved to and the model it is for. Each model has
    /// its own choices, so a draft for another model is ignored.
    /// An inner None explicitly resets the choice to automatic.
    context: Option<(String, Option<u64>)>,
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

/// Where the panel sends a user to switch every chat's model.
const SETTINGS_MODEL_ROW: &str = "in /settings on the Model row";

impl CatalogRow {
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
            (State::Installed, ModelSwitch::SettingsNextTurn) => format!(
                "{name} is downloaded. Choose it {row} to make it the default for every chat from \
                 its next turn, with no restart."
            ),
            (State::Installed, _) => {
                format!("{name} is downloaded. Choose it {row} to switch every chat to it.")
            }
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
    /// Whether the panel or one of its model management dialogs shows.
    pub(super) fn shown(&self) -> bool {
        self.modal.is_some() || self.installs.screen.is_some() || self.removal.is_some()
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

    pub(super) fn reasoning_visible(&self) -> bool {
        self.state.as_ref().is_none_or(|state| {
            !current_efforts(state).is_empty()
                || thinking_levels(state)
                    .iter()
                    .any(|level| *level != ReasoningLevel::Off)
        })
    }

    /// The row label of the chat's model, `claude-opus-5-5` for
    /// `claude/claude-opus-5-5` (EP §6.1, §6.6).
    pub(super) fn model_label(&self) -> Option<&str> {
        let state = self.state.as_ref()?;
        current_model(state).map(ChatModel::label)
    }

    pub(super) fn multiple_providers(&self) -> bool {
        self.state.as_ref().is_some_and(|state| {
            let models = model_pool(state, !state.preferences.scoped_models.is_empty());
            models
                .first()
                .is_some_and(|first| models.iter().any(|model| model.provider != first.provider))
        })
    }

    pub(super) fn provider(&self) -> Option<&str> {
        let state = self.state.as_ref()?;
        Some(&current_model(state)?.provider)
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
        let panel = Panel::new(state, focus);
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
            modal.choose_highlighted(state);
        }
        // Residency and the set the daemon can serve may have changed
        // since attachment, including an install in another terminal.
        if self.models.modal.is_some() {
            self.check_model_jobs();
            if self.paths.is_some()
                && let Some(state) = &self.models.state
                && state.models.iter().any(|model| model.local.is_some())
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
            self.notice(safe_text(&row.remote_detail()));
            return;
        }
        if let Some(command) = row.command() {
            self.models
                .installs
                .queue(Action::CopyText(command.to_owned()));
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
        let Some(state) = &self.models.state else {
            return;
        };
        self.models.unsent = Some(ChatModelUpdate {
            session_id: state.session_id,
            expected_revision: state.preferences.revision,
            change,
        });
        self.models.saving = true;
        self.status = "Saving chat model preferences...".into();
        self.send_chat_model(actions);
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
            self.status = "Chat changed. Model edit skipped.".into();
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
        // The curated model the list highlights has no ID among the chat's
        // models, so the refresh keeps it by its own.
        let catalog_row = self
            .models
            .modal
            .as_ref()
            .zip(self.models.state.as_ref())
            .and_then(|(modal, state)| modal.highlighted_catalog(state))
            .map(|row| row.id);
        if let Some(state) = state {
            self.models.state = Some(state);
        }
        if let (Some(modal), Some(state)) = (&mut self.models.modal, &self.models.state) {
            modal.update(
                state,
                change.as_ref(),
                (was_saving, error.is_some()),
                catalog_row.as_deref(),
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
            Some(ChatModelChange::Batch(_)) => {
                self.models.modal = None;
                self.status = format!(
                    "Model: {} · effort {} · context {}",
                    safe_text(display_label(state)),
                    safe_text(&state.display.thinking),
                    context_summary(state)
                );
            }
            Some(ChatModelChange::Scope(_) | ChatModelChange::ScopedThinking(_)) => {
                self.status = "Model scope saved for this chat.".into();
            }
            None => {}
        }
        if for_next_request {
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
        let limit = state.context_limit;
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
            && (self.models.unsent.is_some()
                || (!self.models.saving
                    && self.models.modal.is_none()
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
        if self.models.modal.is_some() || actions.capacity() == 0 {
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

    pub(super) fn paste_model_search(&mut self, text: &str) {
        if self.allocation_open() {
            return;
        }
        if let (Some(modal), Some(state)) = (&mut self.models.modal, &self.models.state)
            && !text.contains(['\r', '\n'])
            && modal.search.insert(text).is_ok()
        {
            modal.search_changed(state);
            modal.choose_highlighted(state);
            if let Mode::Panel(panel) = &mut modal.mode {
                panel.focus = Focus::List;
            }
        }
    }

    pub(super) fn effective_profile(&self) -> Option<&DisplayProfile> {
        self.models.profile().or(self.profile.as_ref())
    }
}

impl Panel {
    fn new(state: &ChatModelState, focus: Focus) -> Self {
        Self {
            scoped: !state.preferences.scoped_models.is_empty(),
            focus,
            model: None,
            effort: state.display.thinking.clone(),
            effort_changed: false,
            context: None,
        }
    }

    /// Follow values saved elsewhere unless the user already edited them.
    fn refresh(&mut self, state: &ChatModelState) {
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
        if self.context.as_ref().is_some_and(|(id, _)| !available(id)) {
            self.context = None;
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

    fn step_effort(&mut self, state: &ChatModelState, model: Option<&ChatModel>, forward: bool) {
        let Some(model) = model else {
            return;
        };
        let options = effort_ids(model);
        let Some(current) = self.effort_for(state, model) else {
            return;
        };
        let index = options
            .iter()
            .position(|option| *option == current)
            .unwrap_or(0);
        let next = if forward {
            (index + 1).min(options.len() - 1)
        } else {
            index.saturating_sub(1)
        };
        if options[next] != current {
            self.effort.clone_from(&options[next]);
            self.effort_changed = true;
        }
    }

    /// The ceiling the slider shows for `model`: the draft for it, else the
    /// chat's current one.
    fn context_tokens(&self, view: &ContextView, model: Option<&ChatModel>) -> u64 {
        self.context
            .as_ref()
            .filter(|(id, _)| model.is_some_and(|model| model.id == *id))
            .map_or(view.current, |(_, tokens)| tokens.unwrap_or(view.default))
    }

    fn step_context(&mut self, state: &ChatModelState, model: Option<&ChatModel>, forward: bool) {
        let (Some(model), Some(view)) = (model, context_view(state, model)) else {
            return;
        };
        let index = view.index(self.context_tokens(&view, Some(model)));
        let next = if forward {
            (index + 1).min(view.choices.len() - 1)
        } else {
            index.saturating_sub(1)
        };
        if next != index {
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
        // A switch to a local model without a level takes the level saved
        // for the new model, as upstream does, and a switch to a Claude or
        // Codex model can take an effort `[thinking.models]` saves for it,
        // which the preview does not show. So a level or effort the user
        // chose on a model that offers a choice goes with the switch even
        // when it matches the preview. Otherwise an effort or level the
        // daemon would choose anyway needs no change.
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
            // A measurement can change while this panel is open. Never
            // substitute a lower ceiling for an explicit full window.
            let requested = match requested {
                Some(FULL_CONTEXT_TOKENS) if !view.external => Some(FULL_CONTEXT_TOKENS),
                Some(tokens) => {
                    let tokens = view.choices[view.index(*tokens)];
                    (tokens != view.default).then_some(tokens)
                }
                None => None,
            };
            let stored = if view.external {
                state.preferences.context_by_model.get(&model.id).copied()
            } else {
                state.preferences.context_tokens
            };
            if requested != stored {
                changes.push(ChatModelChange::Context(requested));
            }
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
    fn full_available(&self) -> bool {
        !self.external && self.choices.contains(&FULL_CONTEXT_TOKENS)
    }

    /// The tick for `tokens`: the largest choice not above it.
    fn index(&self, tokens: u64) -> usize {
        self.choices
            .iter()
            .rposition(|choice| *choice <= tokens)
            .unwrap_or(0)
    }

    fn label(&self, tokens: u64) -> String {
        if self.external {
            let suffix = match (tokens == self.default, self.recommended) {
                (true, true) => " (Recommended)",
                (true, false) => " (default)",
                (false, _) => "",
            };
            format!("{}{suffix}", short_tokens(tokens))
        } else {
            let max = if self.full_requested && tokens == FULL_CONTEXT_TOKENS {
                " (pinned)"
            } else if Some(&tokens) == self.choices.last() {
                " (max)"
            } else if tokens == self.default {
                " (auto)"
            } else {
                ""
            };
            format!("{}{max}", format_tokens(tokens))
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
        None => default,
        Some(_) if model.is_some_and(|model| model.id == state.display.model) => {
            state.display.context_tokens
        }
        // Only an explicit 1M pin can exceed the ordinary window.
        Some(FULL_CONTEXT_TOKENS) => FULL_CONTEXT_TOKENS.min(last),
        Some(requested) => requested.min(default),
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

/// `200K`, `400K` and `1M`, as Claude Code labels windows.
fn short_tokens(tokens: u64) -> String {
    if tokens >= ONE_MILLION && tokens.is_multiple_of(ONE_MILLION) {
        format!("{}M", tokens / ONE_MILLION)
    } else if tokens >= 1_000 {
        format!("{}K", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

impl Modal {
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

    /// Follow a refresh of the chat's models. `catalog_row` is the curated
    /// model the list highlighted before it, which the selection keeps.
    fn update(
        &mut self,
        state: &ChatModelState,
        change: Option<&ChatModelChange>,
        (saving, failed): (bool, bool),
        catalog_row: Option<&str>,
    ) {
        if (failed || (!saving && change.is_none()))
            && let Mode::Scope { enabled } = &mut self.mode
        {
            *enabled = scope_selection(state);
        }
        if let Mode::Panel(panel) = &mut self.mode {
            panel.refresh(state);
        }
        let items = self.items(state);
        self.restore_selection(state, &items, catalog_row);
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
        let before = self.highlighted_id(state);
        let selected = self.selected;
        let search = self.search.text().to_owned();
        let effect = self.panel_action(key, state, probing, keymap);
        if self.search.text() == search
            && (self.selected != selected
                || matches!(&self.mode, Mode::Panel(panel) if panel.focus != Focus::List))
        {
            self.navigated = true;
        }
        // Editing the search chooses its best match even when that row
        // was only the fallback index of an earlier catalog refresh.
        if self.search.text() != search || self.highlighted_id(state) != before {
            self.choose_highlighted(state);
        }
        effect
    }

    fn panel_action(
        &mut self,
        key: KeyEvent,
        state: &ChatModelState,
        probing: bool,
        keymap: &Keymap,
    ) -> Effect {
        let plain = (key.modifiers - KeyModifiers::SHIFT).is_empty();
        let action = keymap
            .first_match(order::SELECT, &key)
            .or_else(|| keymap.matches(AppModelsSave, &key).then_some(AppModelsSave));
        let count = self.items(state).len();
        let selected = self.selected.min(count.saturating_sub(1));
        let target = self.panel_target(state).cloned();
        // On a provider or older daemon Save still applies this chat's
        // choices. Only a managed model can also open the default picker.
        let save_default = if action == Some(AppModelsSave) {
            self.default_target(state)
        } else {
            None
        };
        let has_context = context_view(state, target.as_ref()).is_some();
        // A probe measures the local engine only.
        let local_context = target.as_ref().is_none_or(|model| model.external.is_none());
        let probe_target = self.probe_targets(target.as_ref());
        // The effort and context rows do not apply to a curated model the
        // daemon does not serve, so the list keeps focus on one.
        let catalog = self.highlighted_catalog(state);
        let Mode::Panel(panel) = &mut self.mode else {
            unreachable!("panel keys require the panel");
        };
        // The panel is one vertical list: models, then effort, then context.
        let rows = if has_context {
            vec![Focus::Effort, Focus::Context]
        } else {
            vec![Focus::Effort]
        };
        let next_row = |focus: Focus, forward: bool| -> Option<Focus> {
            let index = rows.iter().position(|row| *row == focus)?;
            if forward {
                rows.get(index + 1).copied()
            } else {
                index.checked_sub(1).map(|index| rows[index])
            }
        };
        match key.code {
            KeyCode::Tab if plain => {
                if panel.focus == Focus::List && !state.preferences.scoped_models.is_empty() {
                    panel.scoped = !panel.scoped;
                    self.select_current(state);
                } else if catalog.is_none() {
                    panel.focus = match panel.focus {
                        Focus::List => rows[0],
                        focus => next_row(focus, true).unwrap_or(Focus::List),
                    };
                }
            }
            KeyCode::BackTab if plain && catalog.is_none() => {
                panel.focus = match panel.focus {
                    Focus::List => *rows.last().expect("effort row"),
                    focus => next_row(focus, false).unwrap_or(Focus::List),
                };
            }
            // Bare slider keys stay available even if a selector action
            // uses the same key. Modified bindings still reach the keymap.
            KeyCode::Left | KeyCode::Right
                if key.modifiers.is_empty() && panel.focus == Focus::Effort =>
            {
                panel.step_effort(state, target.as_ref(), key.code == KeyCode::Right);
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
                panel.step_context(state, target.as_ref(), key.code == KeyCode::Right);
            }
            KeyCode::End
                if key.modifiers.is_empty() && panel.focus == Focus::Context && local_context =>
            {
                if let Some(model) = target.as_ref()
                    && context_view(state, Some(model)).is_some_and(|view| view.full_available())
                {
                    panel.context = Some((model.id.clone(), Some(FULL_CONTEXT_TOKENS)));
                }
            }
            KeyCode::Home if key.modifiers.is_empty() && panel.focus == Focus::Context => {
                panel.automatic_context(state, target.as_ref());
            }
            KeyCode::Home | KeyCode::End
                if key.modifiers.is_empty() && panel.focus == Focus::Effort => {}
            _ if action == Some(TuiSelectUp) => match panel.focus {
                Focus::List if catalog.is_some() && selected == 0 => self.selected = count - 1,
                Focus::List if selected == 0 || count == 0 => {
                    panel.focus = *rows.last().expect("effort row");
                }
                Focus::List => self.selected = selected - 1,
                focus => panel.focus = next_row(focus, false).unwrap_or(Focus::List),
            },
            _ if action == Some(TuiSelectDown) => match panel.focus {
                Focus::List if catalog.is_some() && selected + 1 >= count => self.selected = 0,
                Focus::List if count == 0 || selected + 1 >= count => panel.focus = rows[0],
                Focus::List => self.selected = selected + 1,
                focus => {
                    panel.focus = next_row(focus, true).unwrap_or_else(|| {
                        self.selected = 0;
                        Focus::List
                    });
                }
            },
            _ if matches!(action, Some(TuiSelectPageUp | TuiSelectPageDown)) && count > 0 => {
                panel.focus = Focus::List;
                self.selected = page(selected, count, action == Some(TuiSelectPageUp));
            }
            // `p` asks for the probe's plan, which starts nothing before
            // Enter, and does nothing while a probe runs. With a search
            // typed, it types.
            KeyCode::Char('p')
                if plain
                    && action.is_none()
                    && local_context
                    && panel.focus == Focus::Context
                    && self.search.is_empty() =>
            {
                if !probing
                    && probe_target
                    && let Some(model) = target
                {
                    return Effect::Probe(model.id);
                }
            }
            _ if catalog.is_some()
                && (action == Some(TuiSelectConfirm)
                    || self.installs.remote && action == Some(AppModelsSave)) =>
            {
                return catalog.map_or(Effect::Stay, |row| Effect::Catalog(Box::new(row)));
            }
            _ if matches!(action, Some(TuiSelectConfirm | AppModelsSave)) && catalog.is_none() => {
                // A probe sets the local ceiling, so a local ceiling chosen
                // while it runs is dropped.
                if probing
                    && panel.context.as_ref().is_some_and(|(id, _)| {
                        state
                            .models
                            .iter()
                            .find(|model| model.id == *id)
                            .is_none_or(|model| model.external.is_none())
                    })
                {
                    panel.context = None;
                }
                let mut changes = panel.changes(state);
                let change = match changes.len() {
                    0 => None,
                    1 => Some(changes.remove(0)),
                    _ => Some(ChatModelChange::Batch(changes)),
                };
                return if let Some(model) = save_default {
                    Effect::ModelDefault(model.id.clone(), change)
                } else {
                    change.map_or(Effect::Close, Effect::Change)
                };
            }
            _ => {
                let previous = self.search.text().to_owned();
                self.edit_search(key, state, keymap);
                if self.search.text() != previous
                    && let Mode::Panel(panel) = &mut self.mode
                {
                    panel.focus = Focus::List;
                }
            }
        }
        Effect::Stay
    }

    fn edit_search(&mut self, key: KeyEvent, state: &ChatModelState, keymap: &Keymap) {
        let previous = self.search.text().to_owned();
        dialog_key(&mut self.search, key, keymap, true);
        if self.search.text() != previous {
            self.search_changed(state);
        }
    }

    fn apply_hint(&self, state: &ChatModelState, keymap: &Keymap) -> String {
        use super::dialog::compact_selector_hint;
        let binding = keymap.text(AppModelsSave);
        if binding.is_empty() || self.default_target(state).is_none() {
            return compact_selector_hint(keymap, "", "apply");
        }
        let save = format!("{binding} set as default");
        if keymap.text(TuiSelectConfirm).is_empty() {
            compact_selector_hint(keymap, &save, "apply")
        } else {
            compact_selector_hint(keymap, "", &format!("apply · {save}"))
        }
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
        // A probe measures the local engine only.
        let local_context = panel
            .and_then(|panel| panel.target(state))
            .is_none_or(|model| model.external.is_none());
        let catalog = self.highlighted_catalog(state);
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
                        "Models available from this daemon".into()
                    },
                    {
                        let hint = |prefix, confirm| {
                            super::dialog::compact_selector_hint(keymap, prefix, confirm)
                        };
                        Line::styled(
                        match panel.focus {
                            Focus::List if self.installs.remote && catalog.is_some() => {
                                hint("", "host instructions")
                            }
                            Focus::List
                                if catalog.as_ref().is_some_and(|row| row.job.is_some()) =>
                            {
                                hint("", "show progress")
                            }
                            Focus::List
                                if catalog.as_ref().is_some_and(|row| {
                                    row.installable() && row.shown_failure().is_some()
                                }) =>
                            {
                                hint("", "show result")
                            }
                            Focus::List
                                if catalog.as_ref().is_some_and(CatalogRow::installable) =>
                            {
                                hint("", "install")
                            }
                            Focus::List
                                if catalog.as_ref().is_some_and(|row| row.command().is_none()) =>
                            {
                                hint("", "how to switch")
                            }
                            Focus::List if catalog.is_some() => hint("", "copy command"),
                            Focus::List => self.apply_hint(state, keymap),
                            Focus::Context if local_context && options.probing => hint("probing…", "apply"),
                            Focus::Context if local_context && self.installs.remote => {
                                hint("←/→ ceiling · Home automatic", "apply")
                            }
                            Focus::Context
                                if local_context
                                    && keymap.matches(AppModelsSave, &KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE)) =>
                            {
                                self.apply_hint(state, keymap)
                            }
                            Focus::Context
                                if local_context && self.probe_targets(panel.target(state)) =>
                            {
                                " ←/→ ceiling · Home automatic · p re-probe hardware".to_owned()
                            }
                            Focus::Context if local_context && self.probe_model.is_some()
                                && self.is_saved_default(panel.target(state)) =>
                            {
                                " ←/→ ceiling · Home automatic · quip restart before measuring"
                                    .to_owned()
                            }
                            Focus::Context if local_context => {
                                " ←/→ ceiling · Home automatic · /probe to review the engine plan"
                                    .to_owned()
                            }
                            Focus::Context | Focus::Effort => hint("←→ adjust", "apply"),
                        },
                        muted,
                    )
                    },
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
        let items = self.items(state);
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
        // The panel marks only the model its rows apply to, which may be
        // hidden by the search, or the curated model the list highlights.
        let marked = match panel {
            Some(_) if catalog.is_some() => Some(selected),
            Some(panel) => panel.target(state).and_then(|target| {
                items
                    .iter()
                    .position(|item| model_id(item) == Some(&target.id))
            }),
            None => Some(selected),
        };
        let list_focused = panel.is_none_or(|panel| panel.focus == Focus::List);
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
            // While a panel row has focus, a quieter marker keeps the model
            // that row applies to identifiable without color.
            let select = match (marked == Some(index), list_focused) {
                (true, true) => Span::styled("→ ", accent),
                (true, false) => Span::styled("› ", muted),
                _ => Span::raw("  "),
            };
            let mark = if item.marked { "✓ " } else { "  " };
            let mark = Span::styled(mark, accent);
            // Preserve size, progress and license when the long catalog
            // name also appears in the selected model's description below.
            let description = item
                .catalog()
                .filter(|_| {
                    item.section == Section::Available
                        && item.label.width() + item.description.width() + 6 > usize::from(width)
                })
                .and_then(|row| {
                    item.description
                        .strip_prefix(&row.name)?
                        .strip_prefix(" · ")
                })
                .unwrap_or(&item.description);
            rows.push(Line::from(vec![
                select,
                mark,
                Span::styled(
                    safe_text(&item.label),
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
            if !compact {
                rows.push(Line::raw(""));
            }
            let controls = self.panel_rows(panel, state, width, options, &mut rows, keymap);
            // The dock clips from the top. Keep the model and both controls
            // on screen even if local memory notes or provider advice wrap.
            // Reserve the borders, hint and two footer rows. The blank
            // above the top border can scroll off before we lose detail.
            let budget = usize::from(height.saturating_sub(5));
            if rows.len() >= budget && catalog.is_none() {
                rows.truncate(budget.max(controls));
                if rows.last().is_some_and(|row| row.width() == 0) {
                    rows.pop();
                }
            } else {
                rows.push(Line::raw(""));
            }
        } else {
            rows.push(Line::raw(""));
        }
        rows.push(hint);
        (rows, cursor)
    }

    fn panel_rows(
        &self,
        panel: &Panel,
        state: &ChatModelState,
        width: u16,
        PanelOptions {
            probing,
            memory,
            allocation,
        }: PanelOptions,
        rows: &mut Vec<Line<'static>>,
        keymap: &Keymap,
    ) -> usize {
        let muted = role("muted");
        let accent = role("accent");
        let selected_style = accent.add_modifier(Modifier::BOLD);
        let width = usize::from(width);
        // A curated model the daemon does not serve has no effort or
        // context of its own, so the rows dim while it is highlighted.
        let catalog = self.highlighted_catalog(state);
        let dimmed = |line: Line<'static>| match catalog {
            Some(_) => Line::from(
                line.spans
                    .into_iter()
                    .map(|span| Span::styled(span.content, role("dim")))
                    .collect::<Vec<_>>(),
            ),
            None => line,
        };
        let cursor =
            |focus: Focus| Span::styled(if panel.focus == focus { "→ " } else { "  " }, accent);
        let label = |text: &'static str, focus: Focus| {
            Span::styled(
                format!("{text:<9}"),
                if panel.focus == focus {
                    accent
                } else {
                    role("text")
                },
            )
        };
        let model = panel.target(state);
        let mut effort = vec![cursor(Focus::Effort), label("Effort", Focus::Effort)];
        match model.and_then(|model| panel.effort_for(state, model).map(|chosen| (model, chosen))) {
            Some((model, chosen)) => {
                let options = effort_ids(model);
                let adjustable = options.len() > 1 && catalog.is_none();
                let shortcut = if adjustable
                    && panel.focus == Focus::List
                    && !allocation
                    && state.preferences.scoped_models.is_empty()
                    && !keymap.matches(
                        TuiSelectCancel,
                        &KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
                    ) {
                    "  Tab then ←→"
                } else {
                    ""
                };
                for (index, option) in options.iter().enumerate() {
                    if index > 0 {
                        effort.push(Span::styled(" · ", muted));
                    }
                    effort.push(if option == &chosen {
                        Span::styled(format!("●{}", safe_text(option)), selected_style)
                    } else {
                        Span::styled(safe_text(option), muted)
                    });
                }
                let used: usize = effort.iter().map(Span::width).sum();
                if used > width {
                    // Keep the selected value visible even at the far end.
                    effort.truncate(2);
                    effort.push(Span::styled(
                        format!("●{}", safe_text(&chosen)),
                        selected_style,
                    ));
                }
                let room = width.saturating_sub(effort.iter().map(Span::width).sum());
                if !shortcut.is_empty() && room >= shortcut.width() {
                    effort.push(Span::styled(shortcut, muted));
                } else if !shortcut.is_empty() && room >= 5 {
                    effort.push(Span::styled("  Tab", muted));
                }
            }
            None => effort.push(Span::styled("not supported by this model", muted)),
        }
        rows.push(dimmed(Line::from(effort)));
        let mut context = context_view(state, model);
        if let Some(view) = &mut context {
            if !view.external
                && let Some((id, requested)) = &panel.context
                && model.is_some_and(|model| model.id == *id)
            {
                view.full_requested = *requested == Some(FULL_CONTEXT_TOKENS);
            }
            let mut slider = vec![cursor(Focus::Context), label("Context", Focus::Context)];
            // While a probe measures, a local ceiling is unknown. An
            // external model's context has no measurement.
            if probing && !view.external {
                slider.push(Span::styled("probing…", muted));
            } else {
                let tag = (!view.external)
                    .then(|| {
                        measurement_tag(
                            if model.is_some_and(|model| model.id != state.display.model) {
                                &view.reason
                            } else {
                                &state.context_reason
                            },
                        )
                    })
                    .flatten();
                let tag_width = tag.as_ref().map_or(0, |tag| tag.width() + 1);
                slider.extend(context_slider(
                    view,
                    view.index(panel.context_tokens(view, model)),
                    width.saturating_sub(11 + tag_width),
                ));
                if let Some(tag) = tag {
                    slider.push(Span::styled(format!(" {tag}"), muted));
                }
            }
            rows.push(dimmed(Line::from(slider)));
        }
        let controls = rows.len();
        rows.push(Line::raw(""));
        let detail = match panel.focus {
            Focus::List if catalog.is_some() => catalog.as_ref().map(|row| {
                if self.installs.remote {
                    row.remote_detail()
                } else if row.job.is_some() || row.installable() {
                    row.install_detail(keymap.display(TuiSelectConfirm))
                } else {
                    row.detail()
                }
            }),
            Focus::List => model.map(|model| {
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
                let name = format!("Model Name: {}{via}.", model.name);
                match keymap.display(TuiSelectConfirm) {
                    "" => name,
                    key => format!("{name} {key} applies the model, effort and context together."),
                }
            }),
            Focus::Effort => model.map(|model| {
                let effort = format!("Reasoning effort for {}.", model.label());
                match keymap.display(AppThinkingCycle) {
                    "" => effort,
                    key => format!("{effort} {key} cycles it in the chat."),
                }
            }),
            Focus::Context => context.as_ref().map(|view| {
                if view.external {
                    format!(
                        "Home selects the default, {}. Lower ceilings compact this chat sooner.",
                        short_tokens(view.default)
                    )
                } else if view.full_available() {
                    "End pins 1M for this chat. Other requests may queue. Home restores automatic sizing.".into()
                } else if view.full_requested {
                    "This chat needs 1M. The current engine offers less. Home restores automatic sizing.".into()
                } else {
                    "Home selects max, which follows the effective ceiling. Lower ceilings compact this chat sooner."
                        .into()
                }
            }),
        };
        let mut notes: Vec<String> = detail.into_iter().collect();
        match &context {
            // The ceiling notes are about the model the rows apply to.
            _ if catalog.is_some() => {}
            Some(view) if view.external => notes.push(view.reason.clone()),
            Some(view) => {
                // The chat-level fields describe the chat's current model.
                let current = model.is_none_or(|model| model.id == state.display.model);
                let (limit, reason) = if current {
                    (state.context_limit, state.context_reason.as_str())
                } else {
                    (view.default, view.reason.as_str())
                };
                let mut note = format!("Effective ceiling {} tokens ({reason}).", grouped(limit));
                if current
                    && (model.is_none_or(|m| m.local.is_none()) || self.probe_targets(model))
                    && !state.context_hint.is_empty()
                {
                    note.push(' ');
                    note.push_str(&state.context_hint);
                }
                notes.push(note);
                if let Some(memory) = memory {
                    let mut note = format!("Model memory: {}.", memory.label());
                    if !self.installs.remote {
                        note.push_str(" Change it in /settings.");
                    }
                    notes.push(note);
                }
            }
            None => {}
        }
        for note in notes {
            for line in wrap(&safe_text(&note), width.saturating_sub(4).max(16)) {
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
        controls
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
fn context_slider(view: &ContextView, chosen: usize, width: usize) -> Vec<Span<'static>> {
    let muted = role("muted");
    let selected = role("accent").add_modifier(Modifier::BOLD);
    let last = view.choices.len().saturating_sub(1);
    let labels: Vec<String> = view
        .choices
        .iter()
        .enumerate()
        .map(|(index, tokens)| {
            let mark = if index == chosen { "●" } else { "" };
            format!("{mark}{}", view.label(*tokens))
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
        || {
            let window = match state.display.context_tokens {
                0 => state.context_limit,
                tokens => tokens.min(state.context_limit),
            };
            compaction_trigger(window)
        },
        |policy| policy.trigger_tokens,
    );
    used > trigger
}

/// "66k" or "max (1.0M)" for status lines, in the footer's token format;
/// "1M" or "default (400K)" for an external model.
fn context_summary(state: &ChatModelState) -> String {
    if let Some(model) = current_model(state).filter(|model| model.external.is_some()) {
        let tokens = short_tokens(state.display.context_tokens);
        return if state.preferences.context_by_model.contains_key(&model.id) {
            tokens
        } else {
            format!("default ({tokens})")
        };
    }
    let tokens = format_tokens(state.display.context_tokens);
    if state.preferences.context_tokens.is_none() {
        format!("max ({tokens})")
    } else {
        tokens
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

/// The efforts a model offers, as ids: an external model's own, else its
/// thinking levels (EP §6.3).
fn effort_ids(model: &ChatModel) -> Vec<String> {
    match &model.external {
        Some(external) => external
            .efforts
            .iter()
            .map(|effort| effort.id.clone())
            .collect(),
        None => model
            .thinking_levels
            .iter()
            .map(|level| level.as_str().to_owned())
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

/// The effort the daemon selects for `model`: the chat's shown one for its
/// own model, else the saved preference when offered, else the model's
/// default (EP §6.3). The chat model state does not carry the efforts
/// `[thinking.models]` saves, so for another Claude or Codex model this
/// predicts the model's default where the daemon applies a saved effort.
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
        .clone()
        .filter(|effort| external.offers_effort(effort))
        .or_else(|| external.default_effort.clone())
        .or_else(|| external.efforts.first().map(|effort| effort.id.clone()))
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

fn model_item(model: &ChatModel, marked: bool, section: Section) -> Item {
    let label = model.label();
    let name = if model.name == model.id || model.name == label {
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
                // Keep the load notice visible at 80 columns. The selected
                // row also gives the full model name below the slider.
                let mut labels = Vec::new();
                if catalog.and_then(configured_model) == Some(model.id.as_str()) {
                    labels.push("default");
                }
                if local.receipt == quip_types::LocalReceipt::Fallback {
                    labels.push("not measured");
                }
                if !local.resident {
                    labels.push("loads on first use (about 20 s)");
                    item.description = labels.join(" · ");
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
    let mut description = format!("{} · {} · {state}", row.name, row.size);
    if section == Section::Available
        && let Some(license) = &row.install.license
    {
        description.push_str(" · ");
        description.push_str(license);
    }
    Item {
        label: row.id.clone(),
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
