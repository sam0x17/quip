use crate::{DisplayProfile, Revision, SessionId};
use serde::{Deserialize, Serialize};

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
    /// Requested per-chat context ceiling. `None` follows the effective
    /// ceiling of the backend generation that serves the chat. A value above
    /// a later, smaller ceiling is kept but clamped when displayed and
    /// routed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    pub scoped_models: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatModel {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub thinking_levels: Vec<ReasoningLevel>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatModelState {
    pub session_id: SessionId,
    pub preferences: ChatModelPreferences,
    pub models: Vec<ChatModel>,
    /// `display.context_tokens` is the chat's effective ceiling: the requested
    /// value clamped to `context_limit`.
    pub display: DisplayProfile,
    /// The effective context ceiling of the current backend generation on
    /// this host. A managed engine's changes when it restarts with a new
    /// capacity measurement. Zero when an older daemon omits it.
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
    /// `context_limit` is the conservative automatic ceiling of a host
    /// without a capacity measurement, below the configured limit, so a chat
    /// longer than it compacts at its next turn until `quip probe` measures
    /// the host. False from older daemons.
    #[serde(default)]
    pub context_conservative: bool,
    /// The level a chat without a saved thinking preference uses when the
    /// selected model offers it; otherwise it uses that model's first level.
    /// `None` when the daemon has no default or is older than this field.
    #[serde(default)]
    pub default_thinking: Option<ReasoningLevel>,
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
    /// `None` follows the backend generation's effective ceiling.
    Context(Option<u64>),
    Scope(Vec<String>),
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
        assert!(!state.context_conservative);
        assert_eq!(state.default_thinking, None);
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
