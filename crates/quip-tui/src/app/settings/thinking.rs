//! The default thinking level list: `[thinking].default`, the level a chat
//! starts at when neither it nor `[thinking.models]` sets one.

use super::{ListPage, Modal};
use crate::app::models::level_description;
use quip_types::PiThinkingLevel;

const TITLE: &str = "Default thinking level for new chats";
const USE_BACKEND: &str = "Use backend default";
/// A saved level Quip's models do not offer, such as an imported `medium`.
const NEAREST_LEVEL: &str = "Each model uses the nearest level it offers";

/// The main page's row: the draft's level, else the backend's default and
/// the level it gives when that is known, as a budget shows `auto (N)`.
pub(super) fn row(level: Option<PiThinkingLevel>, backend: Option<PiThinkingLevel>) -> String {
    match (level, backend) {
        (Some(level), _) => format!("Default thinking: {}", level.as_str()),
        (None, Some(backend)) => {
            format!("Default thinking: backend default ({})", backend.as_str())
        }
        (None, None) => "Default thinking: backend default".into(),
    }
}

impl Modal {
    /// The backend's default level. The chat's model state reports it as
    /// the global default while no default is saved; a saved default takes
    /// its place there, so a draft that drops the saved one shows no level
    /// until it is saved.
    pub(super) fn backend_thinking(&self) -> Option<PiThinkingLevel> {
        self.live
            .thinking_default
            .filter(|_| self.original.thinking_default.is_none())
    }

    /// Quip's levels, with a saved level Quip's models do not offer in its
    /// place among the levels.
    pub(super) fn thinking_choices(&self) -> Vec<PiThinkingLevel> {
        PiThinkingLevel::ALL
            .into_iter()
            .filter(|level| {
                level.reasoning().is_some() || self.draft.thinking_default == Some(*level)
            })
            .collect()
    }

    /// The choice the draft holds; the last for the backend default.
    pub(super) fn current_thinking_choice(&self) -> usize {
        let choices = self.thinking_choices();
        self.draft
            .thinking_default
            .and_then(|level| choices.iter().position(|choice| *choice == level))
            .unwrap_or(choices.len())
    }

    pub(super) fn thinking_page(&self) -> ListPage {
        let current = |held: bool| if held { " (current)" } else { "" };
        let mut options: Vec<String> = self
            .thinking_choices()
            .into_iter()
            .map(|level| {
                let description = level.reasoning().map_or(NEAREST_LEVEL, level_description);
                format!(
                    "{}{}: {description}",
                    level.as_str(),
                    current(self.draft.thinking_default == Some(level))
                )
            })
            .collect();
        options.push(format!(
            "{USE_BACKEND}{}",
            current(self.draft.thinking_default.is_none())
        ));
        ListPage {
            title: TITLE.into(),
            context: Vec::new(),
            options,
            note: None,
        }
    }

    pub(super) fn select_thinking_default(&mut self) {
        let mut candidate = self.draft.clone();
        candidate.thinking_default = self.thinking_choices().get(self.selected).copied();
        self.accept_edit(candidate);
    }
}
