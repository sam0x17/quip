//! Chat-local model controls based on Pi 1.8.0's selectors and shortcuts.
//! See ../../PI-LICENSE for the upstream MIT notice.

use super::{App, completion::match_score, input::dialog_key};
use crate::{editor::Editor, network::Action, palette::role, transcript::safe_text};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_types::{
    ChatModel, ChatModelChange, ChatModelState, ChatModelUpdate, DisplayProfile, ReasoningLevel,
    SessionId,
};
use ratatui::text::{Line, Span};
use tokio::sync::mpsc;

const VISIBLE_ITEMS: usize = 10;

#[derive(Default)]
pub(super) struct Controls {
    state: Option<Box<ChatModelState>>,
    pub(super) modal: Option<Modal>,
    requested: Option<Request>,
    saving: bool,
}

pub(super) enum Request {
    Model(String),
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
    Model { scoped: bool },
    Thinking,
    Scope { enabled: Vec<String> },
}

enum Effect {
    Stay,
    Close,
    Change(ChatModelChange),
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

    pub(super) fn reasoning_visible(&self) -> bool {
        self.state.as_ref().is_none_or(|state| {
            thinking_levels(state)
                .iter()
                .any(|level| *level != ReasoningLevel::Off)
        })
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
        let change = match request {
            Request::Model(query) => {
                let pool = model_pool(state, scoped);
                if query.is_empty() {
                    self.open_model_modal(Mode::Model { scoped }, "");
                    return;
                }
                let mut matches = pool.into_iter().filter(|model| exact_model(&query, model));
                let exact = matches.next().filter(|_| matches.next().is_none());
                if let Some(model) = exact {
                    ChatModelChange::Model(model.id.clone())
                } else {
                    self.open_model_modal(Mode::Model { scoped }, &query);
                    return;
                }
            }
            Request::Thinking(query) if query.is_empty() => {
                self.open_model_modal(Mode::Thinking, "");
                return;
            }
            Request::Thinking(query) => {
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
                        "Current model does not support thinking.".into()
                    } else {
                        format!(
                            "Unknown thinking level \"{}\". Available levels: {}.",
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
                ChatModelChange::Model(models[next].id.clone())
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
    }

    fn open_model_modal(&mut self, mode: Mode, query: &str) {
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
        if let Some(state) = state {
            self.models.state = Some(state);
        }
        if let (Some(modal), Some(state)) = (&mut self.models.modal, &self.models.state) {
            modal.update(state, change.as_ref(), was_saving, error.is_some());
        }
        if change.is_some() {
            self.models.saving = false;
        }
        if let Some(error) = error {
            if change.is_some() || self.models.requested.take().is_some() {
                self.status = safe_text(&error);
            }
            return;
        }
        let Some(state) = &self.models.state else {
            return;
        };
        match change {
            Some(ChatModelChange::Model(_)) => {
                self.models.modal = None;
                self.status = format!("Model: {}", safe_text(&state.display.model));
            }
            Some(ChatModelChange::Thinking(_)) => {
                self.models.modal = None;
                self.status = format!("Thinking level: {}", safe_text(&state.display.thinking));
            }
            Some(ChatModelChange::Scope(_)) => {
                self.status = "Model scope saved for this chat.".into();
            }
            Some(ChatModelChange::Context(_) | ChatModelChange::Batch(_)) => {
                self.models.modal = None;
                self.status = format!(
                    "Model: {} · context {} tokens",
                    safe_text(&state.display.model),
                    state.display.context_tokens
                );
            }
            None => {}
        }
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
        match modal.key(key, state, self.models.saving) {
            Effect::Stay => {}
            Effect::Close => {
                self.models.modal = None;
                if !self.models.saving {
                    self.status.clear();
                }
            }
            Effect::Change(change) => {
                self.set_chat_model(actions, change);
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
        Some(modal.rows(state, width, height))
    }

    pub(super) fn paste_model_search(&mut self, text: &str) {
        if let (Some(modal), Some(state)) = (&mut self.models.modal, &self.models.state)
            && !text.contains(['\r', '\n'])
            && modal.search.insert(text).is_ok()
        {
            modal.search_changed(state);
        }
    }

    pub(super) fn effective_profile(&self) -> Option<&DisplayProfile> {
        self.models.profile().or(self.profile.as_ref())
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
                    ChatModelChange::Scope(_)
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
        self.selected = self.selected.min(self.items(state).len().saturating_sub(1));
    }

    fn items(&self, state: &ChatModelState) -> Vec<Item> {
        let mut items: Vec<_> = match &self.mode {
            Mode::Model { scoped } => model_pool(state, *scoped)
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
            Mode::Thinking => thinking_levels(state)
                .iter()
                .map(|level| {
                    let description = match level {
                        ReasoningLevel::Off => "No reasoning",
                        ReasoningLevel::Low => "Light reasoning",
                        ReasoningLevel::High => "Deep reasoning",
                        ReasoningLevel::Xhigh => "Extra-high reasoning",
                    };
                    Item {
                        value: ChatModelChange::Thinking(*level),
                        label: level.as_str().into(),
                        description: description.into(),
                        marked: level.as_str() == state.display.thinking,
                        search: format!("{} {description}", level.as_str()).to_lowercase(),
                    }
                })
                .collect(),
        };
        let query = self.search.text().trim().to_lowercase();
        if !query.is_empty() {
            let mut matches: Vec<_> = items
                .into_iter()
                .filter_map(|item| match_score(&query, &item.search).map(|score| (score, item)))
                .collect();
            matches.sort_by_key(|(score, _)| *score);
            items = matches.into_iter().map(|(_, item)| item).collect();
        }
        items
    }

    fn key(&mut self, key: KeyEvent, state: &ChatModelState, saving: bool) -> Effect {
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
        if key.code == KeyCode::Tab
            && !ctrl
            && !alt
            && !state.preferences.scoped_models.is_empty()
            && let Mode::Model { scoped } = &mut self.mode
        {
            *scoped = !*scoped;
            self.select_current(state);
            return Effect::Stay;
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
                self.selected = if key.code == KeyCode::PageUp {
                    selected.saturating_sub(VISIBLE_ITEMS)
                } else {
                    (selected + VISIBLE_ITEMS).min(count - 1)
                };
                return Effect::Stay;
            }
            _ => {}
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
        let previous = self.search.text().to_owned();
        dialog_key(&mut self.search, key, true);
        if self.search.text() != previous {
            self.search_changed(state);
        }
        Effect::Stay
    }

    fn rows(
        &self,
        state: &ChatModelState,
        width: u16,
        height: u16,
    ) -> (Vec<Line<'static>>, (u16, u16)) {
        let (title, context, hint) = match &self.mode {
            Mode::Model { scoped } => (
                "Select Model",
                if *scoped {
                    "Scoped models · tab to show all"
                } else if !state.preferences.scoped_models.is_empty() {
                    "All models · tab for scoped models"
                } else {
                    "Models available from this daemon"
                },
                "↑↓ navigate · enter select · escape cancel",
            ),
            Mode::Thinking => (
                "Thinking Level",
                "Shift+Tab cycles thinking levels in this chat",
                "↑↓ navigate · enter select · escape cancel",
            ),
            Mode::Scope { .. } => (
                "Scoped Models",
                "Choose which models Ctrl+P cycles in this chat",
                "enter toggle · ctrl+a all · ctrl+x clear · ctrl+p provider · alt+↑/↓ reorder · escape close",
            ),
        };
        let muted = role("muted");
        let accent = role("accent");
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
        let limit = usize::from(height.saturating_sub(10)).clamp(1, VISIBLE_ITEMS);
        let total = items.len();
        let selected = self.selected.min(total.saturating_sub(1));
        let start = selected
            .saturating_sub(limit / 2)
            .min(total.saturating_sub(limit));
        for (index, item) in items.iter().enumerate().skip(start).take(limit) {
            let select = if selected == index { "→ " } else { "  " };
            let mark = if item.marked { "✓ " } else { "  " };
            let mark = Span::styled(mark, accent);
            rows.push(Line::from(vec![
                Span::styled(select, accent),
                mark,
                Span::styled(
                    safe_text(&item.label),
                    if selected == index {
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
        rows.push(Line::raw(""));
        rows.push(Line::styled(format!(" {hint}"), muted));
        (rows, cursor)
    }
}

fn current_model(state: &ChatModelState) -> Option<&ChatModel> {
    state
        .models
        .iter()
        .find(|model| model.id == state.display.model)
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
    let name = if model.name == model.id {
        ""
    } else {
        &model.name
    };
    Item {
        value: ChatModelChange::Model(model.id.clone()),
        label: model.id.clone(),
        description: if name.is_empty() {
            format!("[{}]", model.provider)
        } else {
            format!("{name}  [{}]", model.provider)
        },
        marked,
        search: format!("{}/{} {}", model.provider, model.id, model.name).to_lowercase(),
    }
}

fn exact_model(query: &str, model: &ChatModel) -> bool {
    query.eq_ignore_ascii_case(&model.id)
        || query.eq_ignore_ascii_case(&format!("{}/{}", model.provider, model.id))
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
