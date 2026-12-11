//! `Default thinking level per model` in `/pi-settings`: Pi 1.8.0's
//! `SteppedSubmenu` with `loop: true`, two `SelectSubmenu` steps drawn by
//! pi-tui's `SelectList`. Step 1 picks a model, step 2 its level, and
//! finishing step 2 starts step 1 again. See ../../PI-LICENSE for the
//! upstream MIT notice.

use super::{MAX_VISIBLE, fit, role, wrap};
use crate::{editor::Editor, transcript::safe_text};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_runtime::model_select::locale_compare;
use quip_types::{ChatModelState, ReasoningLevel};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::collections::BTreeMap;
use unicode_width::UnicodeWidthStr;

/// Pi's `MODEL_PICKER_LAYOUT`: step 1's first column.
const MODEL_COLUMN: (usize, usize) = (12, 46);
/// Pi's `SUBMENU_SELECT_LIST_LAYOUT`: step 2's first column.
const LEVEL_COLUMN: (usize, usize) = (12, 32);
/// `SelectList` shows a description only with more room than this.
const MIN_DESCRIPTION_WIDTH: usize = 10;

/// A model step 1 lists.
struct Model {
    id: String,
    provider: String,
    levels: Vec<ReasoningLevel>,
}

/// What choosing a row does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Value {
    Model(usize),
    /// Step 1's row when there are no models.
    Placeholder,
    Level(ReasoningLevel),
    /// `(clear override)`.
    Clear,
}

/// A `SelectList` row: the label, with a muted `[provider]` after a model
/// ID, and the description in the second column.
struct Item {
    value: Value,
    label: String,
    provider: Option<String>,
    description: Option<String>,
}

impl Item {
    fn width(&self) -> usize {
        self.label.width()
            + self
                .provider
                .as_ref()
                .map_or(0, |provider| provider.width() + 3)
    }
}

enum Step {
    Model { selected: usize },
    Level { model: usize, selected: usize },
}

/// What a key asks of the list.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Stay,
    /// Escape on step 1 goes back to the list.
    Close,
    /// Step 2 chose a level for the model, or `None` to clear its override.
    Chosen {
        model: String,
        level: Option<String>,
    },
}

/// The open submenu.
pub(super) struct Levels {
    /// The chat's models, the chat's model first, then the catalog default,
    /// then by provider.
    models: Vec<Model>,
    /// The level `(clear override)` names.
    global_default: String,
    /// Step 1's search.
    search: Editor,
    step: Step,
}

impl Levels {
    pub(super) fn new(state: Option<&ChatModelState>, global_default: String) -> Self {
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
        Self {
            models,
            global_default,
            search: Editor::new(),
            step: Step::Model { selected: 0 },
        }
    }

    /// The models step, which selects its first row: the chat's model, else
    /// the catalog default, as Pi preselects them.
    fn restart(&mut self) {
        self.search = Editor::new();
        self.step = Step::Model { selected: 0 };
    }

    /// The step's rows, after the search on step 1.
    fn items(&self, levels: &BTreeMap<String, String>) -> Vec<Item> {
        match &self.step {
            Step::Model { .. } => {
                let mut items: Vec<Item> = self
                    .models
                    .iter()
                    .enumerate()
                    .map(|(index, model)| Item {
                        value: Value::Model(index),
                        label: safe_text(&model.id),
                        provider: Some(safe_text(&model.provider)),
                        description: levels.get(&model.id).map(|level| safe_text(level)),
                    })
                    .collect();
                if items.is_empty() {
                    items.push(Item {
                        value: Value::Placeholder,
                        label: "No models available".into(),
                        provider: None,
                        description: Some(
                            "Start the daemon or run quip setup to configure a model".into(),
                        ),
                    });
                }
                quip_types::fuzzy::fuzzy_filter(items, self.search.text(), |item| {
                    let provider = item
                        .provider
                        .as_ref()
                        .map(|provider| format!(" [{provider}]"))
                        .unwrap_or_default();
                    format!(
                        "{}{provider} {}",
                        item.label,
                        item.description.as_deref().unwrap_or_default()
                    )
                })
            }
            Step::Level { model, .. } => {
                let model = &self.models[*model];
                let chosen = levels.get(&model.id);
                // Pi offers `off` alone on a model without reasoning.
                let offered = if model
                    .levels
                    .iter()
                    .any(|level| *level != ReasoningLevel::Off)
                {
                    model.levels.clone()
                } else {
                    vec![ReasoningLevel::Off]
                };
                let mut items: Vec<Item> = offered
                    .into_iter()
                    .map(|level| Item {
                        value: Value::Level(level),
                        label: format!(
                            "{}{}",
                            if chosen.is_some_and(|chosen| chosen == level.as_str()) {
                                "✓ "
                            } else {
                                "  "
                            },
                            level.as_str()
                        ),
                        provider: None,
                        description: Some(super::super::models::level_description(level).into()),
                    })
                    .collect();
                if chosen.is_some() {
                    items.push(Item {
                        value: Value::Clear,
                        label: "  (clear override)".into(),
                        provider: None,
                        description: Some(format!(
                            "Revert to global default ({})",
                            safe_text(&self.global_default)
                        )),
                    });
                }
                items
            }
        }
    }

    fn selected(&mut self) -> &mut usize {
        match &mut self.step {
            Step::Model { selected, .. } | Step::Level { selected, .. } => selected,
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent, levels: &BTreeMap<String, String>) -> Outcome {
        let total = self.items(levels).len();
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let selected = self.selected();
        match key.code {
            KeyCode::Up if key.modifiers.is_empty() => {
                if total > 0 {
                    *selected = selected.checked_sub(1).unwrap_or(total - 1);
                }
            }
            KeyCode::Down if key.modifiers.is_empty() => {
                if total > 0 {
                    *selected = (*selected + 1) % total;
                }
            }
            KeyCode::PageUp if key.modifiers.is_empty() => {
                *selected = selected.saturating_sub(MAX_VISIBLE);
            }
            KeyCode::PageDown if key.modifiers.is_empty() => {
                if total > 0 {
                    *selected = (*selected + MAX_VISIBLE).min(total - 1);
                }
            }
            KeyCode::Enter if key.modifiers.is_empty() => return self.choose(levels),
            KeyCode::Esc => return self.back(),
            KeyCode::Char('c') if control => return self.back(),
            _ => {
                // Only step 1 searches; step 2 ignores other keys.
                if let Step::Model { selected } = &mut self.step {
                    let before = self.search.text().to_owned();
                    super::super::input::dialog_key(&mut self.search, key, true);
                    if self.search.text() != before {
                        *selected = 0;
                    }
                }
            }
        }
        Outcome::Stay
    }

    /// Pasted text goes to step 1's search on one line.
    pub(super) fn paste(&mut self, text: &str) {
        if let Step::Model { selected } = &mut self.step {
            let text: String = text.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
            if !text.is_empty() && self.search.insert(&text).is_ok() {
                *selected = 0;
            }
        }
    }

    fn choose(&mut self, levels: &BTreeMap<String, String>) -> Outcome {
        let items = self.items(levels);
        let index = match &self.step {
            Step::Model { selected, .. } | Step::Level { selected, .. } => *selected,
        };
        let Some(item) = items.get(index) else {
            return Outcome::Stay;
        };
        let model_id = |model: usize| self.models[model].id.clone();
        let outcome = match (item.value, &self.step) {
            (Value::Model(model), _) => {
                let chosen = levels.get(&self.models[model].id).cloned();
                self.step = Step::Level { model, selected: 0 };
                // Pi preselects the saved level.
                let preselect = self.items(levels).iter().position(|item| {
                    matches!(item.value, Value::Level(level)
                        if chosen.as_deref() == Some(level.as_str()))
                });
                *self.selected() = preselect.unwrap_or_default();
                return Outcome::Stay;
            }
            // Pi would open step 2 for its placeholder value, which lists
            // nothing; Quip stays.
            (Value::Placeholder, _) => return Outcome::Stay,
            (Value::Level(level), Step::Level { model, .. }) => Outcome::Chosen {
                model: model_id(*model),
                level: Some(level.as_str().to_owned()),
            },
            (Value::Clear, Step::Level { model, .. }) => Outcome::Chosen {
                model: model_id(*model),
                level: None,
            },
            _ => return Outcome::Stay,
        };
        self.restart();
        outcome
    }

    fn back(&mut self) -> Outcome {
        match self.step {
            Step::Model { .. } => Outcome::Close,
            Step::Level { .. } => {
                self.restart();
                Outcome::Stay
            }
        }
    }

    /// The submenu's lines between the panel's borders, and the search
    /// cursor on step 1.
    pub(super) fn rows(&self, width: u16, levels: &BTreeMap<String, String>) -> super::Rows {
        let columns = usize::from(width);
        let (title, description, layout) = match &self.step {
            Step::Model { .. } => (
                "Per-Model Thinking Level".to_owned(),
                "Step 1/2 · Select a model to configure",
                MODEL_COLUMN,
            ),
            Step::Level { model, .. } => {
                let model = &self.models[*model];
                (
                    format!(
                        "Thinking Level for {} [{}]",
                        safe_text(&model.id),
                        safe_text(&model.provider)
                    ),
                    "Step 2/2 · Select default thinking level for this model",
                    LEVEL_COLUMN,
                )
            }
        };
        let title_style = role("accent").add_modifier(Modifier::BOLD);
        let mut lines: Vec<Line<'static>> = wrap(&title, columns)
            .into_iter()
            .map(|row| Line::styled(row, title_style))
            .collect();
        lines.push(Line::raw(""));
        lines.extend(
            wrap(description, columns)
                .into_iter()
                .map(|row| Line::styled(row, role("muted"))),
        );
        let mut cursor = None;
        let hint = match &self.step {
            Step::Model { .. } => {
                lines.push(Line::raw(""));
                let view = self.search.display(width.saturating_sub(3).max(1), 1);
                cursor = Some((
                    view.cursor.0.saturating_add(2),
                    u16::try_from(lines.len()).unwrap_or(u16::MAX),
                ));
                lines.push(Line::raw(format!(
                    "> {}",
                    view.lines.first().map(String::as_str).unwrap_or_default()
                )));
                "  Type to filter · enter to select · escape/ctrl+c to go back"
            }
            Step::Level { .. } => "  enter to select · escape/ctrl+c to go back",
        };
        lines.push(Line::raw(""));
        let selected = match &self.step {
            Step::Model { selected, .. } | Step::Level { selected, .. } => *selected,
        };
        lines.extend(list(&self.items(levels), selected, columns, layout));
        lines.push(Line::raw(""));
        lines.extend(
            wrap(hint, columns)
                .into_iter()
                .map(|row| Line::styled(row, role("dim"))),
        );
        let lines = lines.into_iter().map(|line| fit(line, columns)).collect();
        (lines, cursor)
    }
}

/// pi-tui's `SelectList.render`: at most ten rows around the selection, the
/// first column sized to the widest label within `layout`, and the
/// position below when rows are hidden.
fn list(
    items: &[Item],
    selected: usize,
    width: usize,
    (min, max): (usize, usize),
) -> Vec<Line<'static>> {
    let muted = role("muted");
    if items.is_empty() {
        return vec![Line::styled("  No matching commands", muted)];
    }
    let total = items.len();
    let visible = total.min(MAX_VISIBLE);
    let start = selected
        .saturating_sub(visible / 2)
        .min(total.saturating_sub(visible));
    let end = (start + visible).min(total);
    let column = items
        .iter()
        .map(|item| item.width() + 2)
        .max()
        .unwrap_or_default()
        .clamp(min, max);
    let mut lines: Vec<Line<'static>> = items[start..end]
        .iter()
        .enumerate()
        .map(|(offset, item)| row(item, start + offset == selected, width, column))
        .collect();
    if start > 0 || end < total {
        lines.push(Line::styled(
            super::super::render::truncate(
                &format!("  ({}/{})", selected + 1, total),
                width.saturating_sub(2),
                "",
            ),
            muted,
        ));
    }
    lines
}

/// pi-tui's `SelectList.renderItem`. A selected row is accent up to a
/// muted `[provider]`, whose color reset leaves the rest in the default
/// color, as Pi's nested theme colors do.
fn row(item: &Item, selected: bool, width: usize, column: usize) -> Line<'static> {
    let accent = role("accent");
    let muted = role("muted");
    let (prefix, outer) = if selected {
        (Span::styled("→ ", accent), accent)
    } else {
        (Span::raw("  "), Style::default())
    };
    let description = item
        .description
        .as_deref()
        .map(|text| {
            text.split(['\r', '\n'])
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
                .trim()
                .to_owned()
        })
        .filter(|text| !text.is_empty());
    if let Some(description) = description
        && width > 40
    {
        let column = column.min(width - 2 - 4).max(1);
        let label = label(item, column.saturating_sub(2).max(1), outer);
        let label_width: usize = label.iter().map(Span::width).sum();
        let spacing = " ".repeat(column.saturating_sub(label_width).max(1));
        let start = 2 + label_width + spacing.len();
        let remaining = width.saturating_sub(start + 2);
        if remaining > MIN_DESCRIPTION_WIDTH {
            let description = super::super::render::truncate(&description, remaining, "");
            let rest = if !selected {
                muted
            } else if item.provider.is_some() {
                Style::default()
            } else {
                accent
            };
            let mut spans = vec![prefix];
            spans.extend(label);
            spans.push(Span::styled(format!("{spacing}{description}"), rest));
            return Line::from(spans);
        }
    }
    let mut spans = vec![prefix];
    spans.extend(label(item, width.saturating_sub(4), outer));
    Line::from(spans)
}

/// The label cut to `width` columns without an ellipsis: the ID in `outer`
/// and the provider muted.
fn label(item: &Item, width: usize, outer: Style) -> Vec<Span<'static>> {
    let mut parts = vec![(item.label.clone(), outer)];
    if let Some(provider) = &item.provider {
        parts[0].0.push(' ');
        parts.push((format!("[{provider}]"), role("muted")));
    }
    let mut remaining = width;
    let mut spans = Vec::new();
    for (text, style) in parts {
        if remaining == 0 {
            break;
        }
        let text = super::super::render::truncate(&text, remaining, "");
        remaining -= text.width();
        spans.push(Span::styled(text, style));
    }
    spans
}
