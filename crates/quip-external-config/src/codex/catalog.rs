//! The Codex model catalog, the default model and Codex 0.175's
//! context-window formula.

use super::layers::CodexConfigView;
use crate::{
    CliQuery, ConfigError, ConfigErrorKind, EnvView, Fs, ReadError, SpawnError, Spawner,
    claude::settings::read_error, label,
};
use serde::Deserialize;

/// Catalog files larger than this are reported and skipped. The bundled
/// catalog's output has the same cap.
pub const MAX_CATALOG_BYTES: u64 = 16 * 1024 * 1024;

/// How errors from the bundled catalog name their source.
pub const BUNDLED_COMMAND: &str = "codex debug models --bundled";

/// Codex's default `effective_context_window_percent`.
pub const DEFAULT_EFFECTIVE_PERCENT: u64 = 95;

/// The window Quip assumes when the catalog gives none for a model.
pub const FALLBACK_CONTEXT_WINDOW: u64 = 128_000;

/// The window interchange assumes, at 95%, when no catalog is available at
/// all (no `codex` on `PATH`).
pub const ASSUMED_CONTEXT_WINDOW: u64 = 272_000;

/// One catalog model. Only these fields are read; unknown fields are
/// ignored.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(default)]
pub struct CatalogEntry {
    pub slug: String,
    pub display_name: Option<String>,
    pub context_window: Option<u64>,
    pub max_context_window: Option<u64>,
    pub effective_context_window_percent: Option<u64>,
    pub auto_compact_token_limit: Option<u64>,
    /// `list` entries appear in Codex's model picker.
    pub visibility: Option<String>,
    /// Lower sorts first.
    pub priority: Option<i64>,
    pub supported_in_api: Option<bool>,
}

/// A parsed catalog. Entries that fail to parse are skipped and counted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalog {
    pub entries: Vec<CatalogEntry>,
    pub skipped: usize,
}

/// Parses a catalog: an object with a `models` array (the shape of
/// `codex debug models --bundled` and `model_catalog_json`) or a bare array.
pub fn parse_catalog(bytes: &[u8], file: &crate::PathLabel) -> Result<Catalog, ConfigError> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Shape {
        Wrapped { models: Vec<serde_json::Value> },
        Bare(Vec<serde_json::Value>),
    }
    let shape: Shape = serde_json::from_slice(bytes).map_err(|error| {
        let mut error = ConfigError::from_json(file.clone(), &error);
        if matches!(error.kind, ConfigErrorKind::WrongType { .. }) {
            error.kind = ConfigErrorKind::WrongType {
                key_path: "models".into(),
            };
        }
        error
    })?;
    let models = match shape {
        Shape::Wrapped { models } | Shape::Bare(models) => models,
    };
    Ok(entries_from(models))
}

/// `models_cache.json`: only `client_version` and `models` are read. The
/// cache's `identity`, `etag` and `fetched_at` are never deserialized, and
/// Quip never writes the file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelsCache {
    pub client_version: Option<String>,
    pub catalog: Catalog,
}

pub fn parse_models_cache(
    bytes: &[u8],
    file: &crate::PathLabel,
) -> Result<ModelsCache, ConfigError> {
    #[derive(Deserialize)]
    struct Cache {
        #[serde(default)]
        client_version: Option<String>,
        #[serde(default)]
        models: Vec<serde_json::Value>,
    }
    let cache: Cache = serde_json::from_slice(bytes)
        .map_err(|error| ConfigError::from_json(file.clone(), &error))?;
    Ok(ModelsCache {
        client_version: cache.client_version,
        catalog: entries_from(cache.models),
    })
}

fn entries_from(models: Vec<serde_json::Value>) -> Catalog {
    let mut catalog = Catalog::default();
    for model in models {
        match serde_json::from_value::<CatalogEntry>(model) {
            Ok(entry) if !entry.slug.is_empty() => catalog.entries.push(entry),
            _ => catalog.skipped += 1,
        }
    }
    catalog
}

/// Where the catalog came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSource {
    /// `model_catalog_json` from a configuration layer.
    ModelCatalogJson,
    /// `$CODEX_HOME/models_cache.json` written by the same Codex version.
    ModelsCache,
    /// `codex debug models --bundled`, run with an empty temporary home.
    Bundled,
    /// No catalog: no readable file and no working `codex`.
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogLoad {
    pub entries: Vec<CatalogEntry>,
    pub source: CatalogSource,
    pub errors: Vec<ConfigError>,
}

/// Loads the catalog as Codex would see it: `model_catalog_json` if a layer
/// sets it; else `models_cache.json` when its `client_version` equals
/// `codex_version`; else the bundled catalog through the spawner; else
/// nothing. Pass `codex_version` from [`crate::spawn::codex_version`].
///
/// Every step that was tried and failed adds to `errors`, including a failed
/// or unparsable bundled query; only a missing `codex` adds nothing.
pub fn load(
    view: &CodexConfigView,
    fs: &dyn Fs,
    spawner: &dyn Spawner,
    env: &EnvView,
    codex_version: Option<&str>,
) -> CatalogLoad {
    let mut errors = Vec::new();
    if let Some(path) = view.model_catalog_json() {
        let file = label(&path, env);
        match fs.read(&path, MAX_CATALOG_BYTES) {
            Ok(bytes) => match parse_catalog(&bytes, &file) {
                Ok(catalog) => {
                    return CatalogLoad {
                        entries: catalog.entries,
                        source: CatalogSource::ModelCatalogJson,
                        errors,
                    };
                }
                Err(error) => errors.push(error),
            },
            Err(error) => errors.push(read_error(file, error)),
        }
    }
    if let Some(version) = codex_version {
        let path = view.home.join("models_cache.json");
        let file = label(&path, env);
        match fs.read(&path, MAX_CATALOG_BYTES) {
            Ok(bytes) => match parse_models_cache(&bytes, &file) {
                Ok(cache) if cache.client_version.as_deref() == Some(version) => {
                    return CatalogLoad {
                        entries: cache.catalog.entries,
                        source: CatalogSource::ModelsCache,
                        errors,
                    };
                }
                Ok(_) => {}
                Err(error) => errors.push(error),
            },
            Err(ReadError::NotFound) => {}
            Err(error) => errors.push(read_error(file, error)),
        }
    }
    let command = crate::PathLabel::new(std::path::Path::new(BUNDLED_COMMAND), None);
    match spawner.run(CliQuery::CodexBundledModels, env) {
        Ok(output) => match parse_catalog(&output.stdout, &command) {
            Ok(catalog) if !catalog.entries.is_empty() => {
                return CatalogLoad {
                    entries: catalog.entries,
                    source: CatalogSource::Bundled,
                    errors,
                };
            }
            Ok(_) => errors.push(ConfigError::new(command, ConfigErrorKind::NoModels)),
            Err(error) => errors.push(error),
        },
        // No `codex` on `PATH` is not a problem with the catalog.
        Err(SpawnError::NotFound) => {}
        Err(error) => errors.push(ConfigError::new(command, ConfigErrorKind::Command(error))),
    }
    CatalogLoad {
        entries: Vec::new(),
        source: CatalogSource::Unavailable,
        errors,
    }
}

/// Codex's default model for each login type. Codex sorts by `priority`,
/// drops entries not `supported_in_api` unless the login uses the ChatGPT
/// backend, and takes the first picker-visible entry. Neither the cache nor
/// the bundled catalog stores the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DefaultModels<'a> {
    /// The default for a ChatGPT login (no `supported_in_api` filter).
    pub chatgpt: Option<&'a CatalogEntry>,
    /// The default for an API-key login.
    pub api: Option<&'a CatalogEntry>,
}

impl<'a> DefaultModels<'a> {
    /// The single answer when the computed candidates agree.
    pub fn agreed(&self) -> Option<&'a CatalogEntry> {
        match (self.chatgpt, self.api) {
            (Some(chatgpt), Some(api)) if chatgpt.slug == api.slug => Some(api),
            (Some(only), None) | (None, Some(only)) => Some(only),
            _ => None,
        }
    }
}

/// `chatgpt_mode`: `Some(true)` for a ChatGPT login, `Some(false)` for an
/// API key, `None` when the login type is unknown, which computes both.
pub fn default_model(entries: &[CatalogEntry], chatgpt_mode: Option<bool>) -> DefaultModels<'_> {
    let mut sorted: Vec<&CatalogEntry> = entries.iter().collect();
    sorted.sort_by_key(|entry| entry.priority.unwrap_or(i64::MAX));
    let visible = |entry: &&CatalogEntry| entry.visibility.as_deref().is_none_or(|v| v == "list");
    let first = |api_only: bool| {
        sorted
            .iter()
            .copied()
            .filter(|entry| !api_only || entry.supported_in_api.unwrap_or(true))
            .find(visible)
    };
    DefaultModels {
        chatgpt: (chatgpt_mode != Some(false))
            .then(|| first(false))
            .flatten(),
        api: (chatgpt_mode != Some(true)).then(|| first(true)).flatten(),
    }
}

/// How Codex counts toward its auto-compaction limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoCompactScope {
    /// The whole context counts (the default).
    #[default]
    Total,
    /// Only growth after the carried prefix counts.
    BodyAfterPrefix,
}

/// The configuration keys that change a model's window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowConfig {
    pub model_context_window: Option<u64>,
    pub model_auto_compact_token_limit: Option<u64>,
    pub scope: AutoCompactScope,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct CodexWindow {
    /// `cw`: the raw context window.
    pub context_window: u64,
    /// `cw × percent / 100`, Codex's hard cap.
    pub effective: u64,
    /// Where Codex compacts automatically.
    pub auto_compact: u64,
    /// The history a carried-in conversation may fill before Codex compacts.
    pub working: u64,
    /// No window was known, so [`FALLBACK_CONTEXT_WINDOW`] was used.
    pub assumed: bool,
}

/// Codex 0.175's formula:
///
/// - `cw = min(model_context_window, max_context_window ?? ∞)` when the
///   config sets `model_context_window`, else
///   `context_window ?? max_context_window`, else 128,000 (assumed);
/// - `effective = cw × effective_context_window_percent / 100` (95 when
///   absent);
/// - `auto = min(model_auto_compact_token_limit ?? auto_compact_token_limit,
///   0.9 × cw)`, or `0.9 × cw` when neither is set;
/// - `working = min(effective, auto)`, or `effective` when the scope is
///   `body_after_prefix`.
pub fn window(entry: Option<&CatalogEntry>, config: &WindowConfig) -> CodexWindow {
    let catalog_context = entry.and_then(|entry| entry.context_window);
    let catalog_max = entry.and_then(|entry| entry.max_context_window);
    let (context_window, assumed) = match config.model_context_window {
        Some(configured) => (configured.min(catalog_max.unwrap_or(u64::MAX)), false),
        None => match catalog_context.or(catalog_max) {
            Some(window) => (window, false),
            None => (FALLBACK_CONTEXT_WINDOW, true),
        },
    };
    let percent = entry
        .and_then(|entry| entry.effective_context_window_percent)
        .unwrap_or(DEFAULT_EFFECTIVE_PERCENT);
    let effective = scale(context_window, percent, 100);
    let cap = scale(context_window, 9, 10);
    let auto_compact = config
        .model_auto_compact_token_limit
        .or_else(|| entry.and_then(|entry| entry.auto_compact_token_limit))
        .map_or(cap, |limit| limit.min(cap));
    let working = match config.scope {
        AutoCompactScope::Total => effective.min(auto_compact),
        AutoCompactScope::BodyAfterPrefix => effective,
    };
    CodexWindow {
        context_window,
        effective,
        auto_compact,
        working,
        assumed,
    }
}

fn scale(value: u64, numerator: u64, denominator: u64) -> u64 {
    u64::try_from(u128::from(value) * u128::from(numerator) / u128::from(denominator))
        .unwrap_or(u64::MAX)
}
