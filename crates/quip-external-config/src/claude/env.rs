//! Claude Code's effective environment for the allowlisted names.
//!
//! Claude Code applies the user layer's `env` and then the managed layer's
//! over the process environment, so settings beat the shell, and an empty
//! string removes the variable. While `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST`
//! is truthy in the process environment, settings files can't set the
//! provider, endpoint, credential or model-name variables
//! (`fixtures/claude-2.1.341/managed-by-host.json`). This is the one merge
//! function both the interchange exporter and the external providers use.

use super::settings::{ClaudeLayerKind, ClaudeSettings, ENV_ALLOWLIST};
use crate::EnvView;
use std::collections::BTreeMap;

/// The host-managed provider switch. Claude Code reads it from the process
/// environment only; a settings `env` entry has no effect.
pub const MANAGED_BY_HOST: &str = "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST";

/// Settings `env` names that don't apply while [`MANAGED_BY_HOST`] is set.
/// Observed with Claude Code 2.1.340 for the credential, endpoint, header,
/// Bedrock and model-name variables and `apiKeyHelper`; the other provider
/// switches, `ANTHROPIC_PROFILE`, the federation and profile variables
/// (`ANTHROPIC_FEDERATION_RULE_ID` and the rest of its set,
/// `ANTHROPIC_CONFIG_DIR`) and `ANTHROPIC_CUSTOM_MODEL_OPTION` follow the
/// same rule by inference.
/// `ANTHROPIC_BETAS`, the `model` key and the window knobs still apply.
pub const IGNORED_WHEN_MANAGED_BY_HOST: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_PROFILE",
    "ANTHROPIC_FEDERATION_RULE_ID",
    "ANTHROPIC_ORGANIZATION_ID",
    "ANTHROPIC_IDENTITY_TOKEN_FILE",
    "ANTHROPIC_IDENTITY_TOKEN",
    "ANTHROPIC_WORKSPACE_ID",
    "ANTHROPIC_SERVICE_ACCOUNT_ID",
    "ANTHROPIC_CONFIG_DIR",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_CUSTOM_MODEL_OPTION",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
];

/// Claude Code's truthiness: `1`, `true`, `yes` or `on`, in any case.
pub fn is_truthy_value(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Whether [`MANAGED_BY_HOST`] is truthy in the snapshot.
pub fn managed_by_host(snapshot: &EnvView) -> bool {
    snapshot.get(MANAGED_BY_HOST).is_some_and(is_truthy_value)
}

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

    /// The short form provider surfaces show next to a variable name, as in
    /// `ANTHROPIC_AUTH_TOKEN, user settings env` (EP §6.5, §6.8).
    pub fn layer_label(self) -> &'static str {
        match self {
            Self::Shell => "environment",
            Self::UserSettings => "user settings env",
            Self::ManagedSettings => "managed settings env",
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
    managed_by_host: bool,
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
        self.value(name).is_some_and(is_truthy_value)
    }

    /// Whether settings files were barred from the provider variables.
    pub fn managed_by_host(&self) -> bool {
        self.managed_by_host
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
/// any layer. Values that are not UTF-8 are treated as unset. While
/// [`MANAGED_BY_HOST`] is set, the names in [`IGNORED_WHEN_MANAGED_BY_HOST`]
/// come from the snapshot only.
pub fn effective(snapshot: &EnvView, settings: &ClaudeSettings) -> ClaudeEnv {
    let managed_by_host = managed_by_host(snapshot);
    let mut values = BTreeMap::new();
    for &name in ENV_ALLOWLIST {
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
            if managed_by_host && IGNORED_WHEN_MANAGED_BY_HOST.contains(name) {
                continue;
            }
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
    ClaudeEnv {
        values,
        managed_by_host,
    }
}
