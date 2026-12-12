//! Chat-local model controls based on the upstream 1.8.0 selectors and shortcuts.
//! See ../../UPSTREAM-LICENSE for the upstream MIT notice.
//!
//! `/model` opens one panel for the model, its reasoning effort, and the
//! chat's context ceiling. `/effort` opens the same panel on the effort row.
//! `/thinking` opens the thinking selector, where Ctrl+S sets the chat's
//! level, as Enter does, and opens the default thinking level for new chats
//! in `/settings` on that level.

use super::{App, input::dialog_key, keys, probe::compaction_trigger, render::format_tokens};
use crate::{editor::Editor, network::Action, transcript::safe_text};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_types::{
    ChatModel, ChatModelChange, ChatModelState, ChatModelUpdate, DisplayProfile,
    ExternalProviderId, ProviderState, ReasoningLevel, SessionId, ThinkingLevel,
    fuzzy::fuzzy_filter,
};
use ratatui::{
    style::Modifier,
    text::{Line, Span},
};
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

// Without a probed terminal, the fallback styles give `dim`, `muted` and
// every other neutral role the same DIM style, so unit tests resolve each
// role to a color of its own to tell which role a line uses.
#[cfg(not(test))]
use crate::palette::role;
#[cfg(test)]
use tests::role;

const VISIBLE_ITEMS: usize = 10;
/// Rows the panel draws besides its model list, plus the surrounding dock.
const PANEL_CHROME_ROWS: u16 = 19;

#[derive(Default)]
pub(super) struct Controls {
    state: Option<Box<ChatModelState>>,
    pub(super) modal: Option<Modal>,
    requested: Option<Request>,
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
}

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
    search: Editor,
    selected: usize,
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
    context: Option<(String, u64)>,
}

enum Effect {
    Stay,
    Close,
    Change(ChatModelChange),
    /// Re-run the hardware probe from the context row.
    Probe,
    /// Ctrl+S in the thinking selector: the chat's level or effort, and
    /// where `/settings` saves it as a default.
    OpenDefault(ChatModelChange),
}

struct Item {
    value: ChatModelChange,
    label: String,
    description: String,
    marked: bool,
    search: String,
}

impl Controls {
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
        let Some(session_id) = self.session.as_ref().map(|session| session.id) else {
            self.status = "Open a chat before changing its model or thinking level.".into();
            return;
        };
        if self.models.saving || self.pending {
            self.status = "Waiting for the current command receipt.".into();
            return;
        }
        let Some(state) = &self.models.state else {
            if self.models.requested.is_none()
                && self.send(actions, Action::ReadChatModels(session_id))
            {
                self.models.requested = Some(request);
                self.status = "Loading chat models...".into();
            }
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
        // A search query already moved the selection to its best match.
        if let (Some(modal), Some(state)) = (&mut self.models.modal, &self.models.state) {
            modal.choose_highlighted(state);
        }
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
            search: Editor::new(),
            selected: 0,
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
        let action = Action::SetChatModels(ChatModelUpdate {
            session_id: state.session_id,
            expected_revision: state.preferences.revision,
            change,
        });
        self.models.saving = self.send(actions, action);
        if self.models.saving {
            self.status = "Saving chat model preferences...".into();
        }
    }

    /// Whether a change of the chat's model or level, or another request,
    /// waits for its answer, which a quiet level change does not cut into.
    pub(super) fn chat_change_pending(&self) -> bool {
        self.models.saving || self.pending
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
        let previous_revision = self
            .models
            .state
            .as_ref()
            .map(|state| state.preferences.revision);
        // The first state since the chat was attached, as at startup.
        let attached = self.models.state.is_none();
        if let Some(state) = state {
            self.models.state = Some(state);
        }
        if let (Some(modal), Some(state)) = (&mut self.models.modal, &self.models.state) {
            modal.update(state, change.as_ref(), was_saving, error.is_some());
        }
        // Only an acknowledgment settles the pending wording; a refresh from
        // another client can arrive first.
        let effort_alias = change.is_some() && std::mem::take(&mut self.models.effort_alias);
        let cycled = change.is_some() && std::mem::take(&mut self.models.cycled);
        let quiet = change.is_some() && std::mem::take(&mut self.models.quiet);
        let refused = change
            .as_ref()
            .and_then(|_| self.models.default_refused.take());
        if change.is_some() {
            self.models.saving = false;
        }
        if let Some(error) = error {
            let revised = self
                .models
                .state
                .as_ref()
                .is_some_and(|state| Some(state.preferences.revision) != previous_revision);
            if change.is_some() && revised && self.models.modal.is_some() {
                // Another client saved first. Keep the drafts so the user can
                // review the refreshed values and apply again.
                self.status =
                    "Chat model settings changed in another client. Review and press Enter to apply."
                        .into();
            } else if change.is_some() || self.models.requested.take().is_some() {
                self.status = safe_text(&error);
            }
            return;
        }
        self.announce_conservative_context(attached);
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
            "Context ceiling: {} tokens, a conservative default until /probe measures it. A \
             longer chat compacts next turn.",
            grouped(limit)
        ));
    }

    pub(super) fn apply_requested_chat_model(&mut self, actions: &mpsc::Sender<Action>) {
        if self.models.state.is_some()
            && let Some(request) = self.models.requested.take()
        {
            self.request_chat_model(actions, request);
        }
    }

    pub(super) fn model_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        let (Some(modal), Some(state)) = (&mut self.models.modal, &self.models.state) else {
            return;
        };
        let previous = modal.scope_draft().map(<[String]>::to_vec);
        let panel = matches!(modal.mode, Mode::Panel(_));
        match modal.key(key, state, self.models.saving, self.models.probing) {
            Effect::Stay => {}
            Effect::Probe => self.open_probe_plan(actions),
            Effect::Close => {
                self.models.modal = None;
                if !self.models.saving {
                    self.status.clear();
                }
            }
            Effect::OpenDefault(change) => self.set_default_thinking(actions, change),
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
        Some(modal.rows(
            state,
            width,
            height,
            self.models.probing,
            self.models.memory,
        ))
    }

    pub(super) fn paste_model_search(&mut self, text: &str) {
        if let (Some(modal), Some(state)) = (&mut self.models.modal, &self.models.state)
            && !text.contains(['\r', '\n'])
            && modal.search.insert(text).is_ok()
        {
            let before = modal.highlighted_id(state);
            modal.search_changed(state);
            if modal.highlighted_id(state) != before {
                modal.choose_highlighted(state);
            }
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
        if self.model.as_ref().is_some_and(|id| {
            *id == state.display.model || !state.models.iter().any(|model| model.id == *id)
        }) {
            self.model = None;
        }
        if self
            .context
            .as_ref()
            .is_some_and(|(id, _)| !state.models.iter().any(|model| model.id == *id))
        {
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
            .map_or(view.current, |(_, tokens)| *tokens)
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
            self.context = Some((model.id.clone(), view.choices[next]));
        }
    }

    /// Home: the default, which is max (automatic) for a local model.
    fn automatic_context(&mut self, state: &ChatModelState, model: Option<&ChatModel>) {
        // Mark the draft even when the slider already shows the default: a
        // stored request above a lowered ceiling looks the same until cleared.
        if let (Some(model), Some(view)) = (model, context_view(state, model)) {
            self.context = Some((model.id.clone(), view.default));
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
            && self.context.as_ref().is_some_and(|(id, _)| *id == model.id)
        {
            let tokens = view.choices[view.index(self.context_tokens(&view, Some(model)))];
            // The default is sent as `None`: automatic for a local model, and
            // for an external one the model's default, which may change later.
            // Compare with the stored request, not its clamped value: choosing
            // the default after the ceiling fell below a saved choice clears it.
            let requested = (tokens != view.default).then_some(tokens);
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
    /// default for an external model, max (automatic) for a local one.
    default: u64,
    external: bool,
    /// The default of a 1M Claude model is labelled `(Recommended)` (§19 D2).
    recommended: bool,
    reason: String,
    /// The chat's ceiling on this model.
    current: u64,
}

impl ContextView {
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
            let max = if Some(&tokens) == self.choices.last() {
                " (max)"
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
    let current = match state.preferences.context_tokens {
        None => last,
        Some(_) if model.is_some_and(|model| model.id == state.display.model) => {
            state.display.context_tokens
        }
        Some(requested) => requested.min(last),
    };
    Some(ContextView {
        choices,
        default: last,
        external: false,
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
                .position(|item| match &item.value {
                    ChatModelChange::Model(id) => id == &state.display.model,
                    ChatModelChange::Thinking(level) => level.as_str() == state.display.thinking,
                    ChatModelChange::Effort(effort) => {
                        effort.as_deref() == Some(state.display.thinking.as_str())
                    }
                    ChatModelChange::Scope(_)
                    | ChatModelChange::ScopedThinking(_)
                    | ChatModelChange::Context(_)
                    | ChatModelChange::Batch(_) => false,
                })
                .unwrap_or(0)
        } else {
            0
        };
    }

    fn search_changed(&mut self, state: &ChatModelState) {
        if self.search.is_empty() {
            self.selected = self.selected.min(self.items(state).len().saturating_sub(1));
        } else {
            self.selected = 0;
        }
    }

    fn update(
        &mut self,
        state: &ChatModelState,
        change: Option<&ChatModelChange>,
        saving: bool,
        failed: bool,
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
        // A chosen model that the refreshed list no longer shows, such as
        // after another client narrowed the scope, is not saved unseen.
        if let Mode::Panel(panel) = &mut self.mode
            && panel
                .model
                .as_ref()
                .is_some_and(|id| !items.iter().any(|item| model_id(item) == Some(id)))
        {
            panel.model = None;
        }
        // Keep the selection on the panel's model by ID: a refresh can
        // reorder the list or switch the chat's model.
        let target = match &self.mode {
            Mode::Panel(panel) => panel.target(state).map(|model| &model.id),
            _ => None,
        };
        self.selected = target
            .and_then(|id| items.iter().position(|item| model_id(item) == Some(id)))
            .unwrap_or_else(|| self.selected.min(items.len().saturating_sub(1)));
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

    /// The rows the search keeps, best match first, ranked by the slash
    /// menu's fuzzy matcher.
    fn items(&self, state: &ChatModelState) -> Vec<Item> {
        let items: Vec<_> = match &self.mode {
            Mode::Panel(panel) => model_pool(state, panel.scoped)
                .into_iter()
                .map(|model| model_item(model, model.id == state.display.model))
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
                .map(|model| model_item(model, enabled.contains(&model.id)))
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
                        value: ChatModelChange::Effort(Some(effort.id.clone())),
                        label: effort.label.clone(),
                        description: effort.description.clone(),
                        marked: effort.id == state.display.thinking,
                        search: format!("{} {}", effort.id, effort.description).to_lowercase(),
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
                        value: ChatModelChange::Thinking(*level),
                        label: level.as_str().into(),
                        search: format!("{} {description}", level.as_str()).to_lowercase(),
                        description,
                        marked: level.as_str() == state.display.thinking,
                    }
                })
                .collect(),
        };
        fuzzy_filter(items, self.search.text(), |item| item.search.clone())
    }

    fn key(
        &mut self,
        key: KeyEvent,
        state: &ChatModelState,
        saving: bool,
        probing: bool,
    ) -> Effect {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if key.code == KeyCode::Esc || (ctrl && key.code == KeyCode::Char('c')) {
            if matches!(self.mode, Mode::Scope { .. }) && ctrl && !self.search.is_empty() {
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
            return self.panel_key(key, state, probing);
        }
        let items = self.items(state);
        let count = items.len();
        let selected = self.selected.min(count.saturating_sub(1));
        match key.code {
            KeyCode::Up | KeyCode::Down if !alt && !ctrl && count > 0 => {
                self.selected = if key.code == KeyCode::Up {
                    (selected + count - 1) % count
                } else {
                    (selected + 1) % count
                };
                return Effect::Stay;
            }
            KeyCode::PageUp | KeyCode::PageDown if count > 0 => {
                self.selected = page(selected, count, key.code == KeyCode::PageUp);
                return Effect::Stay;
            }
            _ => {}
        }
        // `app.thinking.save` (keys::THINKING_SAVE) sets the chat's level and
        // opens the default level for new chats in `/settings` on it.
        if matches!(self.mode, Mode::Thinking) && ctrl && !alt && key.code == KeyCode::Char('s') {
            return match items.get(selected).map(|item| &item.value) {
                Some(
                    change @ (ChatModelChange::Thinking(_) | ChatModelChange::Effort(Some(_))),
                ) => Effect::OpenDefault(change.clone()),
                _ => Effect::Stay,
            };
        }
        if let Mode::Scope { enabled } = &mut self.mode
            && let Some(change) = edit_scope(enabled, state, &items, selected, key)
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
        if key.code == KeyCode::Enter {
            return if matches!(self.mode, Mode::Scope { .. }) {
                Effect::Stay
            } else {
                items
                    .into_iter()
                    .nth(selected)
                    .map_or(Effect::Stay, |item| Effect::Change(item.value))
            };
        }
        self.edit_search(key, state);
        Effect::Stay
    }

    fn panel_key(&mut self, key: KeyEvent, state: &ChatModelState, probing: bool) -> Effect {
        let before = self.highlighted_id(state);
        let effect = self.panel_action(key, state, probing);
        if self.highlighted_id(state) != before {
            self.choose_highlighted(state);
        }
        effect
    }

    fn panel_action(&mut self, key: KeyEvent, state: &ChatModelState, probing: bool) -> Effect {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let count = self.items(state).len();
        let selected = self.selected.min(count.saturating_sub(1));
        let target = self.panel_target(state).cloned();
        let has_context = context_view(state, target.as_ref()).is_some();
        // A probe measures the local engine only.
        let local_context = target.as_ref().is_none_or(|model| model.external.is_none());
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
            KeyCode::Tab if !ctrl && !alt => {
                if panel.focus == Focus::List && !state.preferences.scoped_models.is_empty() {
                    panel.scoped = !panel.scoped;
                    self.select_current(state);
                } else {
                    panel.focus = match panel.focus {
                        Focus::List => rows[0],
                        focus => next_row(focus, true).unwrap_or(Focus::List),
                    };
                }
            }
            KeyCode::BackTab if !ctrl && !alt => {
                panel.focus = match panel.focus {
                    Focus::List => *rows.last().expect("effort row"),
                    focus => next_row(focus, false).unwrap_or(Focus::List),
                };
            }
            KeyCode::Up if !ctrl && !alt => match panel.focus {
                Focus::List if selected == 0 || count == 0 => {
                    panel.focus = *rows.last().expect("effort row");
                }
                Focus::List => self.selected = selected - 1,
                focus => panel.focus = next_row(focus, false).unwrap_or(Focus::List),
            },
            KeyCode::Down if !ctrl && !alt => match panel.focus {
                Focus::List if count == 0 || selected + 1 >= count => panel.focus = rows[0],
                Focus::List => self.selected = selected + 1,
                focus => {
                    panel.focus = next_row(focus, true).unwrap_or_else(|| {
                        self.selected = 0;
                        Focus::List
                    });
                }
            },
            KeyCode::PageUp | KeyCode::PageDown if count > 0 => {
                panel.focus = Focus::List;
                self.selected = page(selected, count, key.code == KeyCode::PageUp);
            }
            KeyCode::Left | KeyCode::Right if !ctrl && !alt && panel.focus == Focus::Effort => {
                panel.step_effort(state, target.as_ref(), key.code == KeyCode::Right);
            }
            // While a probe measures, the ceiling it will set is unknown,
            // so the context row only shows that it is probing.
            KeyCode::Left | KeyCode::Right | KeyCode::Home
                if probing && local_context && panel.focus == Focus::Context => {}
            // `p` asks for the probe's plan, which starts nothing before
            // Enter, and does nothing while a probe runs. With a search
            // typed, it types.
            KeyCode::Char('p')
                if !ctrl
                    && !alt
                    && local_context
                    && panel.focus == Focus::Context
                    && self.search.is_empty() =>
            {
                if !probing {
                    return Effect::Probe;
                }
            }
            KeyCode::Left | KeyCode::Right if !ctrl && !alt && panel.focus == Focus::Context => {
                panel.step_context(state, target.as_ref(), key.code == KeyCode::Right);
            }
            KeyCode::Home if panel.focus == Focus::Context => {
                panel.automatic_context(state, target.as_ref());
            }
            KeyCode::Home | KeyCode::End if panel.focus == Focus::Effort => {}
            KeyCode::Enter => {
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
                return match changes.len() {
                    0 => Effect::Close,
                    1 => Effect::Change(changes.remove(0)),
                    _ => Effect::Change(ChatModelChange::Batch(changes)),
                };
            }
            _ => {
                let previous = self.search.text().to_owned();
                self.edit_search(key, state);
                if self.search.text() != previous
                    && let Mode::Panel(panel) = &mut self.mode
                {
                    panel.focus = Focus::List;
                }
            }
        }
        Effect::Stay
    }

    fn edit_search(&mut self, key: KeyEvent, state: &ChatModelState) {
        let previous = self.search.text().to_owned();
        dialog_key(&mut self.search, key, true);
        if self.search.text() != previous {
            self.search_changed(state);
        }
    }

    fn rows(
        &self,
        state: &ChatModelState,
        width: u16,
        height: u16,
        probing: bool,
        memory: Option<quip_types::MemoryMode>,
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
        let (title, context, hint) = match &self.mode {
            Mode::Panel(panel) => (
                "Select Model",
                if panel.scoped {
                    "Scoped models · tab to show all"
                } else if !state.preferences.scoped_models.is_empty() {
                    "All models · tab for scoped models"
                } else {
                    "Models available from this daemon"
                }
                .to_owned(),
                Line::styled(
                    match panel.focus {
                        Focus::List => " ↑↓ navigate · enter apply · escape cancel",
                        Focus::Context if local_context && probing => {
                            " probing… · ↑↓ navigate · enter apply · escape cancel"
                        }
                        Focus::Context if local_context => {
                            " ←/→ ceiling · Home automatic · p re-probe hardware"
                        }
                        Focus::Context | Focus::Effort => {
                            " ←→ adjust · ↑↓ navigate · enter apply · escape cancel"
                        }
                    },
                    muted,
                ),
            ),
            // Both lines are built from the keybindings.
            Mode::Thinking => (
                "Thinking Level",
                format!(
                    "{} cycles thinking levels in-session",
                    keys::display(keys::THINKING_CYCLE)
                ),
                Line::styled(
                    format!(
                        "  {} to select · {} to set as default in /settings · {} to cancel",
                        keys::display(keys::SELECT_CONFIRM),
                        keys::display(keys::THINKING_SAVE),
                        keys::display(keys::SELECT_CANCEL)
                    ),
                    role("dim"),
                ),
            ),
            Mode::Scope { .. } => (
                "Scoped Models",
                "Choose which models Ctrl+P cycles in this chat".to_owned(),
                Line::styled(
                    " enter toggle · ctrl+a all · ctrl+x clear · ctrl+p provider · alt+↑/↓ reorder · escape close",
                    muted,
                ),
            ),
        };
        let view = self.search.display(width.saturating_sub(3).max(1), 1);
        let mut rows = vec![
            Line::raw(""),
            Line::styled(format!(" {title}"), accent),
            Line::styled(format!(" {context}"), muted),
            Line::raw(format!(
                "> {}",
                view.lines.first().map(String::as_str).unwrap_or_default()
            )),
            Line::raw(""),
        ];
        let cursor = (view.cursor.0.saturating_add(2), 3);
        let items = self.items(state);
        let chrome = if panel.is_some() {
            PANEL_CHROME_ROWS
        } else {
            10
        };
        let limit = usize::from(height.saturating_sub(chrome)).clamp(1, VISIBLE_ITEMS);
        let total = items.len();
        let selected = self.selected.min(total.saturating_sub(1));
        // The panel marks only the model its rows apply to, which may be
        // hidden by the search.
        let marked = match panel {
            Some(panel) => panel.target(state).and_then(|target| {
                items
                    .iter()
                    .position(|item| model_id(item) == Some(&target.id))
            }),
            None => Some(selected),
        };
        let list_focused = panel.is_none_or(|panel| panel.focus == Focus::List);
        let start = selected
            .saturating_sub(limit / 2)
            .min(total.saturating_sub(limit));
        for (index, item) in items.iter().enumerate().skip(start).take(limit) {
            // While a panel row has focus, a quieter marker keeps the model
            // that row applies to identifiable without color.
            let select = match (marked == Some(index), list_focused) {
                (true, true) => Span::styled("→ ", accent),
                (true, false) => Span::styled("› ", muted),
                _ => Span::raw("  "),
            };
            let mark = if item.marked { "✓ " } else { "  " };
            let mark = Span::styled(mark, accent);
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
                Span::styled(format!("  {}", safe_text(&item.description)), muted),
            ]));
        }
        if total == 0 {
            rows.push(Line::styled("  No matches", muted));
        } else if total > limit {
            rows.push(Line::styled(format!("  ({}/{total})", selected + 1), muted));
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
            rows.push(Line::raw(""));
            self.panel_rows(panel, state, width, probing, memory, &mut rows);
        }
        rows.push(Line::raw(""));
        rows.push(hint);
        (rows, cursor)
    }

    fn panel_rows(
        &self,
        panel: &Panel,
        state: &ChatModelState,
        width: u16,
        probing: bool,
        memory: Option<quip_types::MemoryMode>,
        rows: &mut Vec<Line<'static>>,
    ) {
        let muted = role("muted");
        let accent = role("accent");
        let selected_style = accent.add_modifier(Modifier::BOLD);
        let width = usize::from(width);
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
                for (index, option) in effort_ids(model).into_iter().enumerate() {
                    if index > 0 {
                        effort.push(Span::styled(" · ", muted));
                    }
                    effort.push(if option == chosen {
                        Span::styled(format!("●{}", safe_text(&option)), selected_style)
                    } else {
                        Span::styled(safe_text(&option), muted)
                    });
                }
            }
            None => effort.push(Span::styled("not supported by this model", muted)),
        }
        rows.push(Line::from(effort));
        let context = context_view(state, model);
        if let Some(view) = &context {
            let mut slider = vec![cursor(Focus::Context), label("Context", Focus::Context)];
            // While a probe measures, a local ceiling is unknown. An
            // external model's context has no measurement.
            if probing && !view.external {
                slider.push(Span::styled("probing…", muted));
            } else {
                let tag = (!view.external)
                    .then(|| measurement_tag(&state.context_reason))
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
            rows.push(Line::from(slider));
        }
        rows.push(Line::raw(""));
        let detail = match panel.focus {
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
                format!(
                    "Model Name: {}{via}. Enter applies the model, effort and context together.",
                    model.name
                )
            }),
            Focus::Effort => model.map(|model| {
                format!(
                    "Reasoning effort for {}. Shift+Tab cycles it in the chat.",
                    model.label()
                )
            }),
            Focus::Context => context.as_ref().map(|view| {
                if view.external {
                    format!(
                        "Home selects the default, {}. Lower ceilings compact this chat sooner.",
                        short_tokens(view.default)
                    )
                } else {
                    "Home selects max, which follows the effective ceiling. Lower ceilings compact this chat sooner."
                        .into()
                }
            }),
        };
        let mut notes: Vec<String> = detail.into_iter().collect();
        match &context {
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
                if current && !state.context_hint.is_empty() {
                    note.push(' ');
                    note.push_str(&state.context_hint);
                }
                notes.push(note);
                if let Some(memory) = memory {
                    notes.push(format!(
                        "Model memory: {}. Change it in /settings.",
                        memory.label()
                    ));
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
    }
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

fn model_item(model: &ChatModel, marked: bool) -> Item {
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
        value: ChatModelChange::Model(model.id.clone()),
        label: label.to_owned(),
        description: if name.is_empty() {
            format!("[{}]{untested}", model.provider)
        } else {
            format!("{name}  [{}]{untested}", model.provider)
        },
        marked,
        // The search covers `provider/label` and the name (EP §6.1).
        search: format!("{}/{} {}", model.provider, label, model.name).to_lowercase(),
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
    key: KeyEvent,
) -> Option<Option<ChatModelChange>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let selected_id = items.get(selected).and_then(model_id);
    let before = enabled.clone();
    match key.code {
        KeyCode::Enter => {
            let id = selected_id?;
            if enabled.contains(id) {
                enabled.retain(|value| value != id);
            } else {
                enabled.push(id.clone());
            }
        }
        KeyCode::Char('a') if ctrl => {
            for id in items.iter().filter_map(model_id) {
                if !enabled.contains(id) {
                    enabled.push(id.clone());
                }
            }
        }
        KeyCode::Char('x') if ctrl => {
            enabled.retain(|id| !items.iter().any(|item| model_id(item) == Some(id)))
        }
        KeyCode::Char('p') if ctrl => {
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
        KeyCode::Up | KeyCode::Down if alt => {
            let id = selected_id?;
            let index = enabled.iter().position(|value| value == id)?;
            let next = if key.code == KeyCode::Up {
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
    match &item.value {
        ChatModelChange::Model(id) => Some(id),
        _ => None,
    }
}

#[cfg(test)]
pub(super) mod tests;
