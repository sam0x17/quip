//! The thinking level per model pages: `[thinking.models]`, the level a
//! chat on a model starts at when it has none of its own, or for a Claude or
//! Codex model the effort. The first page lists the chat's models by the
//! labels and providers `/model` shows, which typing filters, and the second
//! the levels or efforts of one model, saved under its full ID. Each choice
//! saves at once and returns to the first page.

use super::{Effect, ListPage, Modal, Mode};
use crate::{app::models::level_description, transcript::safe_text};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_runtime::model_select::locale_compare;
use quip_types::{ChatModel, ChatModelState, ReasoningLevel};

const TITLE: &str = "Thinking level per model";
/// Rows Page Up and Page Down move the first page's selection by.
const PAGE: usize = 10;

/// A model the first page lists.
struct Model {
    /// The key its level saves under, such as `claude/claude-opus-5-5`.
    id: String,
    /// The label its `/model` row shows, such as `claude-opus-5-5`.
    label: String,
    provider: String,
    /// The names its page offers, each with what it does: Quip's levels, or
    /// `off` alone without reasoning; or a Claude or Codex model's efforts.
    offered: Vec<(String, String)>,
    /// A Claude or Codex model's default effort, which clearing its level
    /// gives; `None` for Quip's models, whose default is the default level.
    default_effort: Option<Option<String>>,
}

impl Model {
    fn new(model: &ChatModel) -> Self {
        let (offered, default_effort) = match &model.external {
            Some(external) => (
                external
                    .efforts
                    .iter()
                    .map(|effort| (effort.id.clone(), effort.description.clone()))
                    .collect(),
                Some(external.default_effort.clone()),
            ),
            None => {
                let levels = if model
                    .thinking_levels
                    .iter()
                    .any(|level| *level != ReasoningLevel::Off)
                {
                    model.thinking_levels.clone()
                } else {
                    vec![ReasoningLevel::Off]
                };
                let offered = levels
                    .into_iter()
                    .map(|level| {
                        (
                            level.as_str().to_owned(),
                            level_description(level).to_owned(),
                        )
                    })
                    .collect();
                (offered, None)
            }
        };
        Self {
            id: model.id.clone(),
            label: model.label().to_owned(),
            provider: model.provider.clone(),
            offered,
            default_effort,
        }
    }

    fn name(&self) -> String {
        format!("{} [{}]", safe_text(&self.label), safe_text(&self.provider))
    }
}

/// The chat's models, as the daemon last reported them: the chat's model
/// first, then the daemon's default model, then by provider; and the first
/// page's filter.
pub(super) struct Models {
    models: Vec<Model>,
    filter: String,
}

impl Models {
    pub(super) fn new(state: Option<&ChatModelState>) -> Self {
        let mut models: Vec<Model> = state
            .map(|state| {
                // A Claude or Codex model without efforts has nothing to
                // save.
                state
                    .models
                    .iter()
                    .map(Model::new)
                    .filter(|model| !model.offered.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let current = state.map(|state| state.display.model.as_str());
        let default = state
            .and_then(|state| state.models.first())
            .map(|model| model.id.as_str());
        let rank = |model: &Model| {
            if Some(model.id.as_str()) == current {
                0
            } else if Some(model.id.as_str()) == default {
                1
            } else {
                2
            }
        };
        models.sort_by(|a, b| {
            rank(a)
                .cmp(&rank(b))
                .then_with(|| match (rank(a), rank(b)) {
                    (2, 2) => locale_compare(&a.provider, &b.provider),
                    _ => std::cmp::Ordering::Equal,
                })
        });
        Self {
            models,
            filter: String::new(),
        }
    }

    /// The positions of the models the filter keeps, best match first, or
    /// every model in order without a filter.
    fn shown(&self) -> Vec<usize> {
        quip_types::fuzzy::fuzzy_filter((0..self.models.len()).collect(), &self.filter, |&index| {
            let model = &self.models[index];
            format!("{} [{}]", model.label, model.provider)
        })
    }

    /// The first page's rows: the models the filter keeps, then the row
    /// that goes back.
    pub(super) fn rows(&self) -> usize {
        self.shown().len() + 1
    }
}

/// A row of a model's page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    /// The level or effort at this position of [`Model::offered`].
    Level(usize),
    /// Removes the model's level, so its chats use the default.
    Clear,
}

impl Modal {
    /// Opens the first page over the chat's models.
    pub(super) fn open_levels(&mut self, state: Option<&ChatModelState>) {
        self.levels = Some(Models::new(state));
        self.show(Mode::Models);
    }

    /// Opens `model`'s page over the chat's models with `level` selected,
    /// else the first page when the model is not listed.
    pub(super) fn open_model_level(
        &mut self,
        state: Option<&ChatModelState>,
        model: &str,
        level: &str,
    ) {
        self.open_levels(state);
        let Some(index) = self
            .level_models()
            .iter()
            .position(|entry| entry.id == model)
        else {
            return;
        };
        self.show(Mode::ModelLevel(index));
        let offered = &self.level_models()[index].offered;
        if let Some(row) = self
            .level_choices(index)
            .iter()
            .position(|choice| matches!(choice, Choice::Level(at) if offered[*at].0 == level))
        {
            self.selected = row;
        }
    }

    fn level_models(&self) -> &[Model] {
        self.levels.as_ref().map_or(&[], |models| &models.models)
    }

    /// The positions of the models the first page lists.
    fn shown_models(&self) -> Vec<usize> {
        self.levels.as_ref().map_or_else(Vec::new, Models::shown)
    }

    /// Whether the first page lists models to filter.
    pub(super) fn filters_models(&self) -> bool {
        matches!(self.mode, Mode::Models) && !self.level_models().is_empty()
    }

    /// A key on the first page that filters or moves through the models:
    /// typing and Backspace edit the filter and select the first match, Up
    /// and Down wrap around, and Page Up and Page Down move by ten rows and
    /// stop at the ends. Returns `false` for the keys the panel handles.
    pub(super) fn models_key(&mut self, key: KeyEvent) -> bool {
        let rows = self.levels.as_ref().map_or(1, Models::rows);
        let Some(models) = self.levels.as_mut() else {
            return false;
        };
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Up if plain => self.selected = (self.selected + rows - 1) % rows,
            KeyCode::Down if plain => self.selected = (self.selected + 1) % rows,
            KeyCode::PageUp => self.selected = self.selected.saturating_sub(PAGE),
            KeyCode::PageDown => self.selected = (self.selected + PAGE).min(rows - 1),
            KeyCode::Backspace if models.models.is_empty() => return false,
            KeyCode::Backspace => {
                models.filter.pop();
                self.selected = 0;
            }
            KeyCode::Char(character)
                if plain && !character.is_control() && !models.models.is_empty() =>
            {
                models.filter.push(character);
                self.selected = 0;
            }
            _ => return false,
        }
        true
    }

    /// The level a model without one of its own uses, which clearing a
    /// model's level names.
    fn default_level(&self) -> String {
        self.original
            .thinking_default
            .or(self.live.thinking_default)
            .map_or_else(
                || ReasoningLevel::High.as_str().to_owned(),
                |level| level.as_str().to_owned(),
            )
    }

    pub(super) fn models_page(&self) -> ListPage {
        let models = self.level_models();
        let shown = self.shown_models();
        let context = if models.is_empty() {
            vec![
                "No models available.".to_owned(),
                "Start the daemon or run quip setup to configure a model.".to_owned(),
            ]
        } else {
            let filter = self
                .levels
                .as_ref()
                .map_or("", |models| models.filter.as_str());
            vec![
                "A model's level replaces the default thinking level for chats on that model."
                    .to_owned(),
                "Each choice saves at once.".to_owned(),
                match (filter.is_empty(), shown.is_empty()) {
                    (true, _) => "Type to filter the models.".to_owned(),
                    (false, false) => format!("Filter: {}", safe_text(filter)),
                    (false, true) => format!("Filter: {} · no models match", safe_text(filter)),
                },
            ]
        };
        let mut options: Vec<String> = shown
            .iter()
            .map(|&index| {
                let model = &models[index];
                let level = self
                    .shown
                    .levels
                    .get(&model.id)
                    .map_or_else(|| "default".to_owned(), |level| safe_text(level));
                format!("{}: {level}", model.name())
            })
            .collect();
        options.push("Back to settings".into());
        ListPage {
            title: TITLE.into(),
            context,
            options,
            note: None,
        }
    }

    fn level_choices(&self, model: usize) -> Vec<Choice> {
        let Some(model) = self.level_models().get(model) else {
            return Vec::new();
        };
        let mut choices: Vec<Choice> = (0..model.offered.len()).map(Choice::Level).collect();
        if self.shown.levels.contains_key(&model.id) {
            choices.push(Choice::Clear);
        }
        choices
    }

    /// The rows of a model's page.
    pub(super) fn level_rows(&self, model: usize) -> usize {
        self.level_choices(model).len()
    }

    /// The row the model's saved level is on, else the first.
    pub(super) fn current_level_choice(&self, model: usize) -> usize {
        let Some(entry) = self.level_models().get(model) else {
            return 0;
        };
        let saved = self.shown.levels.get(&entry.id);
        self.level_choices(model)
            .iter()
            .position(|choice| {
                matches!(choice, Choice::Level(at) if saved == Some(&entry.offered[*at].0))
            })
            .unwrap_or_default()
    }

    pub(super) fn level_page(&self, model: usize) -> ListPage {
        let Some(entry) = self.level_models().get(model) else {
            return ListPage {
                title: TITLE.into(),
                context: Vec::new(),
                options: Vec::new(),
                note: None,
            };
        };
        let saved = self.shown.levels.get(&entry.id);
        let options = self
            .level_choices(model)
            .into_iter()
            .map(|choice| match choice {
                Choice::Level(at) => {
                    let (name, description) = &entry.offered[at];
                    let current = if saved == Some(name) {
                        " (current)"
                    } else {
                        ""
                    };
                    if description.is_empty() {
                        format!("{}{current}", safe_text(name))
                    } else {
                        format!("{}{current}: {}", safe_text(name), safe_text(description))
                    }
                }
                Choice::Clear => match &entry.default_effort {
                    None => format!("Use the default ({})", safe_text(&self.default_level())),
                    Some(Some(effort)) => {
                        format!("Use the model's default ({})", safe_text(effort))
                    }
                    Some(None) => "Use the model's default".to_owned(),
                },
            })
            .collect();
        let context = if entry.default_effort.is_some() {
            "An effort for this chat's model also becomes the chat's effort."
        } else {
            "A level for this chat's model also becomes the chat's level."
        };
        ListPage {
            title: format!("Thinking level for {}", entry.name()),
            context: vec![context.to_owned()],
            options,
            note: None,
        }
    }

    /// Enter on the first page: a model opens its page, and the last row
    /// goes back.
    pub(super) fn select_model(&mut self) {
        match self.shown_models().get(self.selected) {
            Some(&model) => self.show(Mode::ModelLevel(model)),
            None => self.show(Mode::Main),
        }
    }

    /// Enter on a model's page: the level is saved, or the model's level
    /// cleared, and the first page shows again on the model.
    pub(super) fn select_level(&mut self, model: usize) -> Effect {
        let Some(choice) = self.level_choices(model).get(self.selected).copied() else {
            return Effect::Stay;
        };
        let Some(entry) = self.level_models().get(model) else {
            return Effect::Stay;
        };
        let id = entry.id.clone();
        let level = match choice {
            Choice::Level(at) => Some(entry.offered[at].0.clone()),
            Choice::Clear => None,
        };
        let previous = match &level {
            Some(level) => self.shown.levels.insert(id.clone(), level.clone()),
            None => self.shown.levels.remove(&id),
        };
        self.show(Mode::Models);
        Effect::Level {
            model: id,
            level,
            previous,
        }
    }
}
