//! The default thinking level list: `[thinking].default`, the level a chat
//! starts at when neither it nor `[thinking.models]` sets one.

use super::{ListPage, Modal};
use crate::app::models::level_description;
use quip_types::PiThinkingLevel;

const TITLE: &str = "Default thinking level for new chats";
const USE_BACKEND: &str = "Use backend default";
/// A level only Pi has, such as one imported from Pi's settings.
const PI_LEVEL: &str = "Pi level; each model uses the nearest level it offers";

/// The main page's row.
pub(super) fn row(level: Option<PiThinkingLevel>) -> String {
    format!(
        "Default thinking: {}",
        level.map_or("backend default", PiThinkingLevel::as_str)
    )
}

impl Modal {
    /// Quip's levels, with a saved level that only Pi has in Pi's order.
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
                let description = level.reasoning().map_or(PI_LEVEL, level_description);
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
