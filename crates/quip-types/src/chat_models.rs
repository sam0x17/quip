use crate::{DisplayProfile, Revision, SessionId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningLevel {
    Off,
    Low,
    #[default]
    High,
    Xhigh,
}

impl ReasoningLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::High => "high",
            Self::Xhigh => "xhigh",
        }
    }

    /// Qwen's reasoning overrides preserve the base top_k.
    pub const fn sampling(self) -> Sampling {
        match self {
            Self::Off => Sampling {
                temperature: 0.7,
                top_p: 0.8,
                top_k: Some(20),
            },
            Self::Low | Self::High | Self::Xhigh => Sampling {
                temperature: 1.0,
                top_p: 0.95,
                top_k: Some(20),
            },
        }
    }
}

/// The seven thinking levels, from least to most effort. Quip offers a
/// subset as [`ReasoningLevel`], and external models offer efforts;
/// [`ThinkingLevel::clamp`] and [`ThinkingLevel::clamp_by`] map onto
/// them. The wire form is the lowercase name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevel {
    /// Every level, from least to most effort.
    pub const ALL: [Self; 7] = [
        Self::Off,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// Exact names only: names are lowercase and case-sensitive.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.as_str() == text)
    }

    /// The Quip level with the same name, if Quip has one.
    pub const fn reasoning(self) -> Option<ReasoningLevel> {
        match self {
            Self::Off => Some(ReasoningLevel::Off),
            Self::Low => Some(ReasoningLevel::Low),
            Self::High => Some(ReasoningLevel::High),
            Self::Xhigh => Some(ReasoningLevel::Xhigh),
            Self::Minimal | Self::Medium | Self::Max => None,
        }
    }

    /// The nearest level a model offers, as the upstream `clampThinkingLevel`:
    /// the requested level, else the first offered level above it, else the
    /// nearest below it. A model that offers no levels has no thinking
    /// setting, so the result is `None`.
    pub fn clamp(self, offered: &[ReasoningLevel]) -> Option<ReasoningLevel> {
        self.clamp_by(offered, |level| Some(Self::from(*level)))
            .copied()
    }

    /// [`ThinkingLevel::clamp`] over any list of settings, such as an
    /// external model's efforts: `level` names the thinking level each setting
    /// stands for, and settings without one are never chosen. The first
    /// setting for the chosen level wins. `None` when no setting has a level.
    pub fn clamp_by<T>(self, offered: &[T], level: impl Fn(&T) -> Option<Self>) -> Option<&T> {
        let requested = self as usize;
        let setting = |candidate: &Self| {
            offered
                .iter()
                .find(|setting| level(setting) == Some(*candidate))
        };
        Self::ALL[requested..]
            .iter()
            .find_map(setting)
            .or_else(|| Self::ALL[..requested].iter().rev().find_map(setting))
    }
}

impl From<ReasoningLevel> for ThinkingLevel {
    fn from(level: ReasoningLevel) -> Self {
        match level {
            ReasoningLevel::Off => Self::Off,
            ReasoningLevel::Low => Self::Low,
            ReasoningLevel::High => Self::High,
            ReasoningLevel::Xhigh => Self::Xhigh,
        }
    }
}

impl std::fmt::Display for ThinkingLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The diagnostic for an unknown thinking level.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "Invalid thinking level \"{0}\". Valid values: off, minimal, low, medium, high, xhigh, max"
)]
pub struct InvalidThinkingLevel(pub String);

impl std::str::FromStr for ThinkingLevel {
    type Err = InvalidThinkingLevel;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text).ok_or_else(|| InvalidThinkingLevel(text.to_owned()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sampling {
    pub temperature: f64,
    pub top_p: f64,
    pub top_k: Option<u32>,
}

/// Per-chat overrides. An empty scope lets model cycling use every available model.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatModelPreferences {
    pub revision: Revision,
    pub model: Option<String>,
    pub thinking: Option<ReasoningLevel>,
    /// Requested per-chat context ceiling. `None` follows the daemon's
    /// effective ceiling. A value above a later, smaller ceiling is kept but
    /// clamped when displayed and routed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    pub scoped_models: Vec<String>,
    /// Thinking levels that model cycling applies with particular scoped
    /// models, as `--models a:high` gives them. Every key is in `scoped_models`.
    /// Each level is stored as requested and clamped to its model's levels
    /// or efforts where it applies, when cycling. Omitted
    /// when empty, so older binaries ignore it; one that rewrites the record
    /// drops it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub scoped_thinking: BTreeMap<String, ThinkingLevel>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatModel {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub thinking_levels: Vec<ReasoningLevel>,
    /// The largest context a chat on this model can use: the daemon's
    /// effective ceiling, which a per-chat ceiling can only lower. Zero from
    /// daemons older than this field.
    #[serde(default)]
    pub context_tokens: u64,
    /// The most output tokens one request may ask for. Zero from older daemons.
    #[serde(default)]
    pub output_tokens: u32,
    /// Whether the model accepts image input. False from older daemons.
    #[serde(default)]
    pub images: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatModelState {
    pub session_id: SessionId,
    pub preferences: ChatModelPreferences,
    pub models: Vec<ChatModel>,
    /// `display.context_tokens` is the chat's effective ceiling: the requested
    /// value clamped to `context_limit`.
    pub display: DisplayProfile,
    /// The daemon's effective context ceiling for this backend and host. Zero
    /// when an older daemon omits it.
    #[serde(default)]
    pub context_limit: u64,
    /// Selectable per-chat ceilings in ascending order. The last entry is
    /// `context_limit`, which selects automatic sizing.
    #[serde(default)]
    pub context_choices: Vec<u64>,
    /// Why `context_limit` has its value, such as a configured backend limit
    /// or a dated capacity measurement.
    #[serde(default)]
    pub context_reason: String,
    /// What raising `context_limit` would take, such as a larger configured
    /// backend limit or a new capacity measurement. Empty from older daemons.
    #[serde(default)]
    pub context_hint: String,
    /// The level this chat gets on its current model without a level of its
    /// own: the level saved for that model in `[thinking.models]`, else the
    /// saved `[thinking].default`, else the daemon's default, clamped to the
    /// model's levels as [`ThinkingLevel::clamp`] clamps them, else the model's first level.
    /// `None` when the model offers no levels or the daemon is older than
    /// this field. Daemons from before saved thinking levels send their own
    /// default when the model offers it.
    #[serde(default)]
    pub default_thinking: Option<ReasoningLevel>,
    /// The global default level, which the thinking selector marks
    /// ` · default`: the saved `[thinking].default` as a [`ThinkingLevel`] name, as
    /// saved and unclamped, else the daemon's default. A level this chat's
    /// model lacks marks no level. `None` when the daemon has no default or
    /// is older than this field; omitted when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_default: Option<String>,
    /// The level this chat gets when it switches to each other model without
    /// choosing a level, by model ID, as the daemon's switch rule gives it:
    /// the level saved for that model or the saved default when one applies,
    /// else the chat's own level clamped to the model, else the level the
    /// model gets by default. Models without levels are left out. Empty from
    /// daemons older than this field, which keep the chat's own level on a
    /// model that offers it; omitted when empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub switch_thinking: BTreeMap<String, ReasoningLevel>,
}

/// The models a daemon routes, independent of any chat.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatModelCatalog {
    /// In the daemon's order. Empty when the daemon has no inference backend.
    pub models: Vec<ChatModel>,
    /// The model a chat without a saved model uses.
    pub default_model: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatModelUpdate {
    pub session_id: SessionId,
    pub expected_revision: Revision,
    pub change: ChatModelChange,
}

/// Changes apply to the stored chat preferences with one revision check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ChatModelChange {
    Model(String),
    Thinking(ReasoningLevel),
    /// `None` follows the daemon's effective ceiling.
    Context(Option<u64>),
    /// Also drops the scoped thinking levels of models it removes.
    Scope(Vec<String>),
    /// Replaces the scoped thinking levels. Each model must be in the scope
    /// that results from the whole change, so a batch may set the scope
    /// before or after this. Any thinking level is accepted for any model, as
    /// `--models a:max` is; it is clamped where it applies.
    ScopedThinking(BTreeMap<String, ThinkingLevel>),
    /// Applies several non-batch changes in order as one revision. A thinking
    /// level is validated against the model selected earlier in the batch.
    Batch(Vec<ChatModelChange>),
}

/// Maximum number of changes accepted in one [`ChatModelChange::Batch`].
pub const MAX_CHAT_MODEL_BATCH: usize = 8;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_and_state_accept_records_written_before_context_ceilings() {
        let preferences: ChatModelPreferences = serde_json::from_str(
            r#"{"revision":3,"model":"local-qwen4","thinking":"low","scoped_models":[]}"#,
        )
        .unwrap();
        assert_eq!(preferences.context_tokens, None);
        assert!(
            !serde_json::to_string(&preferences)
                .unwrap()
                .contains("context_tokens")
        );
        let state: ChatModelState = serde_json::from_value(serde_json::json!({
            "session_id": SessionId::new(),
            "preferences": preferences,
            "models": [],
            "display": {
                "model": "local-qwen4",
                "thinking": "low",
                "context_tokens": 65_536,
                "automatic_compaction": true,
            },
        }))
        .unwrap();
        assert_eq!(state.context_limit, 0);
        assert!(state.context_choices.is_empty());
        assert!(state.context_reason.is_empty());
        assert!(state.context_hint.is_empty());
        assert_eq!(state.default_thinking, None);
        assert_eq!(state.thinking_default, None);
        assert!(state.switch_thinking.is_empty());
        let wire = serde_json::to_string(&state).unwrap();
        assert!(!wire.contains("thinking_default"));
        assert!(!wire.contains("switch_thinking"));
    }

    #[test]
    fn saved_level_fields_keep_their_spelling_and_older_clients_ignore_them() {
        let state = ChatModelState {
            session_id: SessionId::new(),
            preferences: ChatModelPreferences {
                revision: 2,
                thinking: Some(ReasoningLevel::High),
                ..ChatModelPreferences::default()
            },
            models: vec![ChatModel {
                id: "local-qwen4-standard".into(),
                thinking_levels: vec![ReasoningLevel::Off, ReasoningLevel::Low],
                ..ChatModel::default()
            }],
            display: DisplayProfile {
                model: "local-qwen4".into(),
                thinking: "high".into(),
                context_tokens: 65_536,
                automatic_compaction: true,
                context_policy: None,
            },
            context_limit: 65_536,
            context_choices: vec![65_536],
            context_reason: String::new(),
            context_hint: String::new(),
            default_thinking: Some(ReasoningLevel::High),
            thinking_default: Some("medium".into()),
            switch_thinking: BTreeMap::from([("local-qwen4-standard".into(), ReasoningLevel::Low)]),
        };
        let wire = serde_json::to_value(&state).unwrap();
        assert_eq!(wire["thinking_default"], "medium");
        assert_eq!(
            wire["switch_thinking"],
            serde_json::json!({"local-qwen4-standard": "low"})
        );
        assert_eq!(
            serde_json::from_value::<ChatModelState>(wire.clone()).unwrap(),
            state
        );

        /// `ChatModelState` as a client from before these fields has it,
        /// with the same serde attributes.
        #[derive(Debug, PartialEq, Deserialize)]
        struct BeforeSavedLevels {
            session_id: SessionId,
            preferences: ChatModelPreferences,
            models: Vec<ChatModel>,
            display: DisplayProfile,
            #[serde(default)]
            context_limit: u64,
            #[serde(default)]
            context_choices: Vec<u64>,
            #[serde(default)]
            context_reason: String,
            #[serde(default)]
            context_hint: String,
            #[serde(default)]
            default_thinking: Option<ReasoningLevel>,
        }
        let older: BeforeSavedLevels = serde_json::from_value(wire).unwrap();
        assert_eq!(
            older,
            BeforeSavedLevels {
                session_id: state.session_id,
                preferences: state.preferences,
                models: state.models,
                display: state.display,
                context_limit: state.context_limit,
                context_choices: state.context_choices,
                context_reason: state.context_reason,
                context_hint: state.context_hint,
                default_thinking: state.default_thinking,
            }
        );
    }

    #[test]
    fn scoped_thinking_is_optional_and_has_a_stable_wire_form() {
        let older: ChatModelPreferences = serde_json::from_str(
            r#"{"revision":2,"model":null,"thinking":null,"scoped_models":["a","b"]}"#,
        )
        .unwrap();
        assert!(older.scoped_thinking.is_empty());
        assert!(
            !serde_json::to_string(&older)
                .unwrap()
                .contains("scoped_thinking")
        );
        // Levels Quip's local models lack keep their spelling.
        let scoped = ChatModelPreferences {
            scoped_thinking: BTreeMap::from([
                ("a".into(), ThinkingLevel::Medium),
                ("b".into(), ThinkingLevel::Max),
            ]),
            ..older
        };
        let wire = serde_json::to_value(&scoped).unwrap();
        assert_eq!(
            wire["scoped_thinking"],
            serde_json::json!({"a": "medium", "b": "max"})
        );
        assert_eq!(
            serde_json::from_value::<ChatModelPreferences>(wire).unwrap(),
            scoped
        );
        let change = ChatModelChange::Batch(vec![
            ChatModelChange::Scope(vec!["a".into(), "b".into()]),
            ChatModelChange::ScopedThinking(scoped.scoped_thinking.clone()),
        ]);
        let wire = serde_json::to_value(&change).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"type": "batch", "data": [
                {"type": "scope", "data": ["a", "b"]},
                {"type": "scoped_thinking", "data": {"a": "medium", "b": "max"}},
            ]})
        );
        assert_eq!(
            serde_json::from_value::<ChatModelChange>(wire).unwrap(),
            change
        );
        for level in ThinkingLevel::ALL {
            let wire = serde_json::to_value(level).unwrap();
            assert_eq!(wire, level.as_str());
            assert_eq!(
                serde_json::from_value::<ThinkingLevel>(wire).unwrap(),
                level
            );
        }
        assert!(serde_json::from_str::<ThinkingLevel>(r#""High""#).is_err());
    }

    #[test]
    fn the_catalog_request_and_reply_have_stable_wire_forms() {
        let request = serde_json::to_value(crate::ClientAction::ListChatModels).unwrap();
        assert_eq!(request, serde_json::json!({"type": "list_chat_models"}));
        assert!(matches!(
            serde_json::from_value(request).unwrap(),
            crate::ClientAction::ListChatModels
        ));
        let catalog = ChatModelCatalog {
            models: vec![ChatModel {
                id: "primary".into(),
                context_tokens: 200_000,
                ..ChatModel::default()
            }],
            default_model: Some("primary".into()),
        };
        let reply =
            serde_json::to_value(crate::ServerResult::ChatModelCatalog(catalog.clone())).unwrap();
        assert_eq!(reply["type"], "chat_model_catalog");
        assert_eq!(reply["data"]["default_model"], "primary");
        assert_eq!(reply["data"]["models"][0]["context_tokens"], 200_000);
        let crate::ServerResult::ChatModelCatalog(decoded) = serde_json::from_value(reply).unwrap()
        else {
            panic!("expected a catalog");
        };
        assert_eq!(decoded, catalog);
    }

    #[test]
    fn model_limits_are_optional_in_both_directions() {
        // A daemon from before the limits sends models without them.
        let older: ChatModel = serde_json::from_value(serde_json::json!({
            "id": "local-qwen4",
            "name": "Qwen4",
            "provider": "oMLX",
            "thinking_levels": ["off", "high"],
        }))
        .unwrap();
        assert_eq!(
            older,
            ChatModel {
                id: "local-qwen4".into(),
                name: "Qwen4".into(),
                provider: "oMLX".into(),
                thinking_levels: vec![ReasoningLevel::Off, ReasoningLevel::High],
                ..ChatModel::default()
            }
        );
        // A client from before them ignores the new keys, as this struct
        // without them shows.
        #[derive(Deserialize)]
        struct BeforeLimits {
            id: String,
            thinking_levels: Vec<ReasoningLevel>,
        }
        let current = ChatModel {
            context_tokens: 262_144,
            output_tokens: 32_768,
            images: true,
            ..older
        };
        let wire = serde_json::to_value(&current).unwrap();
        assert_eq!(wire["context_tokens"], 262_144);
        assert_eq!(wire["output_tokens"], 32_768);
        assert_eq!(wire["images"], true);
        let decoded: BeforeLimits = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(decoded.id, "local-qwen4");
        assert_eq!(decoded.thinking_levels.len(), 2);
        assert_eq!(serde_json::from_value::<ChatModel>(wire).unwrap(), current);
    }

    #[test]
    fn automatic_context_and_batches_have_stable_wire_forms() {
        let change = ChatModelChange::Batch(vec![
            ChatModelChange::Model("local-qwen4".into()),
            ChatModelChange::Context(None),
            ChatModelChange::Context(Some(65_536)),
        ]);
        let wire = serde_json::to_value(&change).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"type": "batch", "data": [
                {"type": "model", "data": "local-qwen4"},
                {"type": "context", "data": null},
                {"type": "context", "data": 65_536},
            ]})
        );
        assert_eq!(
            serde_json::from_value::<ChatModelChange>(wire).unwrap(),
            change
        );
    }
}
