use quip_types::{SystemPatch, ToolDefinition};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The section holding the user's global `SYSTEM.md`. While present, its
/// value replaces `content` as the prompt's base text. The colon keeps the
/// name apart from every section Quip or Pi generates.
pub const SYSTEM_OVERRIDE_SECTION: &str = "quip:system";

/// Sections and tools preserve insertion order. Replacing a name keeps its slot;
/// deleting and adding it again places it at the end.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SystemState {
    pub content: String,
    pub sections: Vec<(String, String)>,
    pub tools: Vec<ToolDefinition>,
}

impl SystemState {
    pub fn apply(&mut self, patch: &SystemPatch) {
        let mut state = SystemAccumulator::from(std::mem::take(self));
        state.apply(patch);
        *self = state.finish();
    }

    /// The text the prompt starts with: the override section when present,
    /// otherwise `content`.
    pub fn base_text(&self) -> &str {
        self.sections
            .iter()
            .find(|(name, _)| name == SYSTEM_OVERRIDE_SECTION)
            .map_or(self.content.as_str(), |(_, value)| value.as_str())
    }

    /// The section values the prompt carries after [`Self::base_text`].
    pub fn prompt_sections(&self) -> impl Iterator<Item = &str> {
        self.sections
            .iter()
            .filter(|(name, _)| name != SYSTEM_OVERRIDE_SECTION)
            .map(|(_, value)| value.as_str())
    }

    pub fn render_prompt(&self) -> String {
        std::iter::once(self.base_text())
            .chain(self.prompt_sections())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// A complete state suitable for a new compaction checkpoint.
    pub fn checkpoint(&self) -> SystemPatch {
        SystemPatch {
            text: Some(self.content.clone()),
            sections: self
                .sections
                .iter()
                .map(|(name, text)| (name.clone(), Some(text.clone())))
                .collect(),
            tools_added: self.tools.clone(),
            tools_removed: Vec::new(),
        }
    }
}

pub(super) struct OrderedValues<T> {
    slots: Vec<Option<(String, T)>>,
    positions: BTreeMap<String, usize>,
}

impl<T> Default for OrderedValues<T> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            positions: BTreeMap::new(),
        }
    }
}

impl<T: Clone> OrderedValues<T> {
    pub fn patch(&mut self, name: &str, value: Option<&T>) {
        match (self.positions.get(name).copied(), value) {
            (Some(index), Some(value)) => self.slots[index] = Some((name.into(), value.clone())),
            (Some(index), None) => {
                self.slots[index] = None;
                self.positions.remove(name);
            }
            (None, Some(value)) => {
                self.positions.insert(name.into(), self.slots.len());
                self.slots.push(Some((name.into(), value.clone())));
            }
            (None, None) => {}
        }
    }

    pub fn into_entries(self) -> Vec<(String, T)> {
        self.slots.into_iter().flatten().collect()
    }
}

#[derive(Default)]
pub(super) struct SystemAccumulator {
    content: String,
    sections: OrderedValues<String>,
    tools: OrderedValues<ToolDefinition>,
}

impl From<SystemState> for SystemAccumulator {
    fn from(state: SystemState) -> Self {
        let mut result = Self {
            content: state.content,
            ..Self::default()
        };
        for (name, text) in state.sections {
            result.sections.patch(&name, Some(&text));
        }
        for tool in state.tools {
            result.tools.patch(&tool.name, Some(&tool));
        }
        result
    }
}

impl SystemAccumulator {
    pub fn apply(&mut self, patch: &SystemPatch) {
        if let Some(text) = patch.text.as_deref().filter(|text| !text.is_empty()) {
            if !self.content.is_empty() {
                self.content.push_str("\n\n");
            }
            self.content.push_str(text);
        }
        for (name, value) in &patch.sections {
            self.sections.patch(name, value.as_ref());
        }
        for name in &patch.tools_removed {
            self.tools.patch(name, None);
        }
        for tool in &patch.tools_added {
            self.tools.patch(&tool.name, Some(tool));
        }
    }

    pub fn finish(self) -> SystemState {
        SystemState {
            content: self.content,
            sections: self.sections.into_entries(),
            tools: self
                .tools
                .into_entries()
                .into_iter()
                .map(|(_, tool)| tool)
                .collect(),
        }
    }
}
