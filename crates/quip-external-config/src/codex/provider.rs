//! The provider id Codex filters threads by and resumes them with.
//!
//! Codex refuses to resume a thread whose saved provider is not configured,
//! and a resume cannot change it, so anything Quip stamps must be the id
//! Codex resolves and must be configured. Only ids are read here; nothing a
//! provider table holds is.

use super::layers::{CodexConfigView, LayerKind};
use crate::PathLabel;
use std::fmt;

/// Codex 0.175's built-in provider ids.
pub const BUILTIN_PROVIDERS: [&str; 6] = [
    "openai",
    "ollama",
    "lmstudio",
    "amazon-bedrock",
    "amazon-bedrock-runtime",
    "gcp",
];

/// Codex's fallback when nothing selects a provider.
pub const DEFAULT_PROVIDER: &str = "openai";

/// Where the provider id came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderSource {
    /// Pinned by `requirements.toml`.
    Requirements,
    /// `managed_config.toml`, which overrides every other layer and Codex's
    /// command-line overrides, so it pins the provider too.
    ManagedConfig,
    /// The profile Quip's `[providers.codex] profile` selects.
    ProfileConfig,
    UserConfig,
    SystemConfig,
    /// Codex's default, `openai`.
    Default,
    /// An explicit `--codex-provider`.
    Override,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ProviderChoice {
    pub id: String,
    /// A built-in id, or one with a `[model_providers.<id>]` table in a
    /// readable non-project layer.
    pub configured: bool,
    pub source: ProviderSource,
    /// The file that selected the id, when one did.
    pub file: Option<PathLabel>,
}

/// The provider Codex would use: the requirements pin, else the highest
/// non-project layer's `model_provider`, else `openai`.
pub fn effective_provider(view: &CodexConfigView) -> ProviderChoice {
    if let Some(pin) = &view.pin {
        return choice(
            view,
            &pin.id,
            ProviderSource::Requirements,
            Some(pin.file.clone()),
        );
    }
    if let Some(layer) = view
        .base_layers()
        .filter(|layer| layer.values.model_provider.is_some())
        .last()
    {
        let source = match layer.kind {
            LayerKind::Managed => ProviderSource::ManagedConfig,
            LayerKind::Profile => ProviderSource::ProfileConfig,
            LayerKind::User => ProviderSource::UserConfig,
            LayerKind::System | LayerKind::Project => ProviderSource::SystemConfig,
        };
        let id = layer.values.model_provider.as_deref().unwrap_or_default();
        return choice(view, id, source, Some(layer.file.clone()));
    }
    choice(view, DEFAULT_PROVIDER, ProviderSource::Default, None)
}

/// Whether Codex knows `id`: a built-in or a `[model_providers.<id>]` table
/// in a non-project layer.
pub fn is_configured(view: &CodexConfigView, id: &str) -> bool {
    BUILTIN_PROVIDERS.contains(&id)
        || view
            .base_layers()
            .any(|layer| layer.values.provider_tables.iter().any(|table| table == id))
}

/// Why an explicit provider choice was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderOverrideError {
    /// No readable configuration defines the id.
    NotConfigured { id: String },
    /// `requirements.toml` or `managed_config.toml` pins another provider.
    Pinned {
        id: String,
        pinned: String,
        /// [`ProviderSource::Requirements`] or [`ProviderSource::ManagedConfig`].
        by: ProviderSource,
    },
}

impl fmt::Display for ProviderOverrideError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured { id } => write!(
                f,
                "Codex has no configuration for provider \"{}\"; Codex would refuse to resume a thread stamped with it.",
                printable(id)
            ),
            Self::Pinned { id, pinned, by } => write!(
                f,
                "{} provider \"{}\", so \"{}\" cannot be used.",
                match by {
                    ProviderSource::ManagedConfig => "Codex managed configuration forces",
                    _ => "Codex requirements pin",
                },
                printable(pinned),
                printable(id)
            ),
        }
    }
}

impl std::error::Error for ProviderOverrideError {}

/// Validates an explicit provider: it must be configured and must not
/// contradict a provider that requirements or managed configuration force,
/// because Codex would run with the forced one and hide the thread.
pub fn override_provider(
    view: &CodexConfigView,
    id: &str,
) -> Result<ProviderChoice, ProviderOverrideError> {
    let effective = effective_provider(view);
    if matches!(
        effective.source,
        ProviderSource::Requirements | ProviderSource::ManagedConfig
    ) && effective.id != id
    {
        return Err(ProviderOverrideError::Pinned {
            id: id.to_owned(),
            pinned: effective.id,
            by: effective.source,
        });
    }
    if !is_configured(view, id) {
        return Err(ProviderOverrideError::NotConfigured { id: id.to_owned() });
    }
    Ok(choice(view, id, ProviderSource::Override, None))
}

fn choice(
    view: &CodexConfigView,
    id: &str,
    source: ProviderSource,
    file: Option<PathLabel>,
) -> ProviderChoice {
    ProviderChoice {
        id: id.to_owned(),
        configured: is_configured(view, id),
        source,
        file,
    }
}

/// Provider ids are labels, but they come from files: print only plain ids.
pub fn printable(id: &str) -> &str {
    let plain = (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if plain { id } else { "<id>" }
}
