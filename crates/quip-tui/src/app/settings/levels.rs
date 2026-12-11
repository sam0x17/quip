//! The thinking level per model pages: `[thinking.models]`, the level a
//! chat on a model starts at when it has none of its own. The first page
//! lists the chat's models with their levels, the second the levels of one
//! model. Each choice saves at once and returns to the first page.

use super::{Effect, ListPage, Modal, Mode};
use crate::{app::models::level_description, transcript::safe_text};
use quip_runtime::model_select::locale_compare;
use quip_types::{ChatModelState, ReasoningLevel};

const TITLE: &str = "Thinking level per model";

/// A model the first page lists.
struct Model {
    id: String,
    provider: String,
    levels: Vec<ReasoningLevel>,
}

impl Model {
    fn name(&self) -> String {
        format!("{} [{}]", safe_text(&self.id), safe_text(&self.provider))
    }

    /// The levels the model offers, or `off` alone without reasoning.
    fn offered(&self) -> Vec<ReasoningLevel> {
        if self
            .levels
            .iter()
            .any(|level| *level != ReasoningLevel::Off)
        {
            self.levels.clone()
        } else {
            vec![ReasoningLevel::Off]
        }
    }
}

/// The chat's models, as the daemon last reported them: the chat's model
/// first, then the daemon's default model, then by provider.
pub(super) struct Models(Vec<Model>);

impl Models {
    pub(super) fn new(state: Option<&ChatModelState>) -> Self {
        let mut models: Vec<Model> = state
            .map(|state| {
                state
                    .models
                    .iter()
                    .map(|model| Model {
                        id: model.id.clone(),
                        provider: model.provider.clone(),
                        levels: model.thinking_levels.clone(),
                    })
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
        Self(models)
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
}

/// A row of a model's page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    Level(ReasoningLevel),
    /// Removes the model's level, so its chats use the default.
    Clear,
}

impl Modal {
    /// Opens the first page over the chat's models.
    pub(super) fn open_levels(&mut self, state: Option<&ChatModelState>) {
        self.levels = Some(Models::new(state));
        self.show(Mode::Models);
    }

    fn level_models(&self) -> &[Model] {
        self.levels.as_ref().map_or(&[], |models| &models.0)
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
        let context = if models.is_empty() {
            vec![
                "No models available.".to_owned(),
                "Start the daemon or run quip setup to configure a model.".to_owned(),
            ]
        } else {
            vec![
                "A model's level replaces the default thinking level for chats on that model."
                    .to_owned(),
                "Each choice saves at once.".to_owned(),
            ]
        };
        let mut options: Vec<String> = models
            .iter()
            .map(|model| {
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
        let mut choices: Vec<Choice> = model.offered().into_iter().map(Choice::Level).collect();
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
        let saved = self
            .level_models()
            .get(model)
            .and_then(|model| self.shown.levels.get(&model.id));
        self.level_choices(model)
            .iter()
            .position(|choice| {
                matches!(choice, Choice::Level(level) if saved.map(String::as_str) == Some(level.as_str()))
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
                Choice::Level(level) => format!(
                    "{}{}: {}",
                    level.as_str(),
                    if saved.map(String::as_str) == Some(level.as_str()) {
                        " (current)"
                    } else {
                        ""
                    },
                    level_description(level)
                ),
                Choice::Clear => format!("Use the default ({})", safe_text(&self.default_level())),
            })
            .collect();
        ListPage {
            title: format!("Thinking level for {}", entry.name()),
            context: vec![
                "A level for this chat's model also becomes the chat's level.".to_owned(),
            ],
            options,
            note: None,
        }
    }

    /// Enter on the first page: a model opens its page, and the last row
    /// goes back.
    pub(super) fn select_model(&mut self) {
        if self.selected < self.level_models().len() {
            self.show(Mode::ModelLevel(self.selected));
        } else {
            self.show(Mode::Main);
        }
    }

    /// Enter on a model's page: the level is saved, or the model's level
    /// cleared, and the first page shows again on the model.
    pub(super) fn select_level(&mut self, model: usize) -> Effect {
        let Some(choice) = self.level_choices(model).get(self.selected).copied() else {
            return Effect::Stay;
        };
        let Some(id) = self.level_models().get(model).map(|model| model.id.clone()) else {
            return Effect::Stay;
        };
        let level = match choice {
            Choice::Level(level) => Some(level.as_str().to_owned()),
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
