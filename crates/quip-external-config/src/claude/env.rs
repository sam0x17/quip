//! Claude Code's effective environment for the allowlisted names.
//!
//! Claude Code applies the user layer's `env` and then the managed layer's
//! over the process environment, so settings beat the shell, and an empty
//! string removes the variable. This is the one merge function both the
//! interchange exporter and the external providers use.

use super::settings::{ClaudeLayerKind, ClaudeSettings, ENV_ALLOWLIST};
use crate::EnvView;
use std::collections::BTreeMap;

/// Where an effective value came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvSource {
    /// The snapshot: the invoking shell, or a chat's captured environment.
    Shell,
    UserSettings,
    ManagedSettings,
}

impl EnvSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Shell => "the environment",
            Self::UserSettings => "the env block of user settings",
            Self::ManagedSettings => "the env block of managed settings",
        }
    }
}

impl From<ClaudeLayerKind> for EnvSource {
    fn from(kind: ClaudeLayerKind) -> Self {
        match kind {
            ClaudeLayerKind::User => Self::UserSettings,
            ClaudeLayerKind::Managed => Self::ManagedSettings,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvValue {
    pub value: String,
    pub source: EnvSource,
}

/// The effective values of [`ENV_ALLOWLIST`]. Nothing else is held.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeEnv {
    values: BTreeMap<&'static str, EnvValue>,
}

impl ClaudeEnv {
    pub fn get(&self, name: &str) -> Option<&EnvValue> {
        self.values.get(name)
    }

    pub fn value(&self, name: &str) -> Option<&str> {
        self.get(name).map(|value| value.value.as_str())
    }

    /// Claude Code's truthiness: `1`, `true`, `yes` or `on`, in any case.
    pub fn is_truthy(&self, name: &str) -> bool {
        self.value(name).is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
    }

    /// A non-negative integer value with its source.
    pub fn number(&self, name: &str) -> Option<(u64, EnvSource)> {
        let value = self.get(name)?;
        value
            .value
            .trim()
            .parse::<u64>()
            .ok()
            .map(|number| (number, value.source))
    }

    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &EnvValue)> {
        self.values.iter().map(|(name, value)| (*name, value))
    }
}

/// Builds the effective allowlisted environment: the snapshot, then the user
/// layer's `env`, then the managed layer's. Empty values remove a variable at
/// any layer. Values that are not UTF-8 are treated as unset.
pub fn effective(snapshot: &EnvView, settings: &ClaudeSettings) -> ClaudeEnv {
    let mut values = BTreeMap::new();
    for name in ENV_ALLOWLIST {
        if let Some(value) = snapshot.get(name).filter(|value| !value.is_empty()) {
            values.insert(
                name,
                EnvValue {
                    value: value.to_owned(),
                    source: EnvSource::Shell,
                },
            );
        }
    }
    for layer in settings.layers() {
        for (name, value) in &layer.view.env {
            if value.is_empty() {
                values.remove(name);
            } else {
                values.insert(
                    name,
                    EnvValue {
                        value: value.clone(),
                        source: layer.kind.into(),
                    },
                );
            }
        }
    }
    ClaudeEnv { values }
}
