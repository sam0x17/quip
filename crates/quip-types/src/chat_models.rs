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
    pub display: DisplayProfile,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatModelUpdate {
    pub session_id: SessionId,
    pub expected_revision: Revision,
    pub change: ChatModelChange,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ChatModelChange {
    Model(String),
    Thinking(ReasoningLevel),
    Scope(Vec<String>),
}
