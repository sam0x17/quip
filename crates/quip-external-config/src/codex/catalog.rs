//! The Codex model catalog, the default model, the models Quip can drive
//! (EP §5.3.4) and Codex 0.175's context-window formula.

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
/// ignored. A wrong type on a field after `supported_in_api` reads as absent
/// instead of dropping the entry, as Codex's own lenient fields do.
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
    #[serde(deserialize_with = "lenient")]
    pub default_reasoning_level: Option<String>,
    /// The efforts the model accepts, in catalog order.
    #[serde(deserialize_with = "lenient_levels")]
    pub supported_reasoning_levels: Vec<ReasoningLevel>,
    /// `text`, `image` and `audio`; Codex reads an absent list as text and
    /// image.
    #[serde(deserialize_with = "lenient")]
    pub input_modalities: Option<Vec<String>>,
    /// Absent means supported, as in Codex.
    #[serde(deserialize_with = "lenient")]
    pub supports_reasoning_summary_parameter: Option<bool>,
    #[serde(deserialize_with = "lenient")]
    pub default_reasoning_summary: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub support_verbosity: Option<bool>,
    #[serde(deserialize_with = "lenient")]
    pub default_verbosity: Option<String>,
    /// Codex's Responses Lite shape, which Quip doesn't send yet.
    #[serde(deserialize_with = "lenient")]
    pub use_responses_lite: Option<bool>,
    /// `direct`, `code_mode` or `code_mode_only`; Codex reads any other
    /// value as absent.
    #[serde(deserialize_with = "lenient")]
    pub tool_mode: Option<String>,
}

/// One `supported_reasoning_levels` entry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(default)]
pub struct ReasoningLevel {
    pub effort: String,
    pub description: String,
}

/// The tool mode Quip can't drive: Codex hides plain function tools from
/// these models.
pub const CODE_MODE_ONLY: &str = "code_mode_only";

impl CatalogEntry {
    /// Whether Quip's plain function tools fit the model (EP §5.3.4): not
    /// Responses Lite, and a tool mode that keeps direct tools. Codex reads
    /// an unknown tool mode as absent, and so does this.
    pub fn is_drivable(&self) -> bool {
        self.use_responses_lite != Some(true) && self.tool_mode.as_deref() != Some(CODE_MODE_ONLY)
    }

    /// Whether Codex's picker shows the model.
    pub fn is_listed(&self) -> bool {
        self.visibility
            .as_deref()
            .is_none_or(|visibility| visibility == "list")
    }

    /// Whether an API key may use the model.
    pub fn in_api(&self) -> bool {
        self.supported_in_api.unwrap_or(true)
    }

    /// Whether the model takes image input; Codex's default is text and
    /// image.
    pub fn accepts_images(&self) -> bool {
        self.input_modalities
            .as_ref()
            .is_none_or(|modalities| modalities.iter().any(|modality| modality == "image"))
    }

    /// Whether a request may carry `reasoning.summary`.
    pub fn supports_summaries(&self) -> bool {
        self.supports_reasoning_summary_parameter.unwrap_or(true)
    }

    /// The efforts with plain ids (lower-case letters, digits and `_`, at
    /// most 32 bytes), in catalog order and without repeats.
    pub fn efforts(&self) -> Vec<&ReasoningLevel> {
        let mut efforts: Vec<&ReasoningLevel> = Vec::new();
        for level in &self.supported_reasoning_levels {
            if is_plain_value(&level.effort)
                && !efforts.iter().any(|known| known.effort == level.effort)
            {
                efforts.push(level);
            }
        }
        efforts
    }

    /// Whether the catalog offers `effort` for this model.
    pub fn offers_effort(&self, effort: &str) -> bool {
        self.efforts().iter().any(|level| level.effort == effort)
    }
}

/// A catalog or configuration keyword Quip may echo: lower-case letters,
/// digits and `_`, at most 32 bytes.
pub fn is_plain_value(value: &str) -> bool {
    (1..=32).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// A field whose wrong type reads as its default.
fn lenient<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

/// `supported_reasoning_levels`, keeping the entries that parse.
fn lenient_levels<'de, D>(deserializer: D) -> Result<Vec<ReasoningLevel>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    let serde_json::Value::Array(items) = value else {
        return Ok(Vec::new());
    };
    Ok(items
        .into_iter()
        .filter_map(|item| serde_json::from_value::<ReasoningLevel>(item).ok())
        .filter(|level| !level.effort.is_empty())
        .collect())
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
    /// The bytes the entries came from, which the Codex pipe's pure catalog
    /// is built from (CP §4.4); empty when no catalog was found.
    pub bytes: CatalogBytes,
}

/// A catalog's bytes: model metadata, never a credential. Shown by length.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CatalogBytes(pub std::sync::Arc<[u8]>);

impl CatalogBytes {
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for CatalogBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CatalogBytes({} bytes)", self.0.len())
    }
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
                        bytes: CatalogBytes(bytes.into()),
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
                        bytes: CatalogBytes(bytes.into()),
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
                    bytes: CatalogBytes(output.stdout.into()),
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
        bytes: CatalogBytes::default(),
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

/// The default model Quip uses with an API credential (EP §4.3.3): Codex's
/// API default when Quip can drive it, else the highest-priority drivable
/// model that Codex lists and an API key may use, else any drivable one.
/// `replaced` is Codex's default when Quip chose another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuipDefault<'a> {
    pub model: Option<&'a CatalogEntry>,
    pub replaced: Option<&'a CatalogEntry>,
}

impl QuipDefault<'_> {
    /// "Codex's default `gpt-lite` uses a tool format Quip doesn't support
    /// yet; using `gpt-5.5`", with the two slugs, when the default was
    /// replaced.
    pub fn note(&self) -> Option<String> {
        let (replaced, model) = (self.replaced?, self.model?);
        Some(format!(
            "Codex's default {} uses a tool format Quip doesn't support yet; using {}",
            replaced.slug, model.slug
        ))
    }
}

/// `untested`: `[providers.codex] untested_models`, which keeps Codex's
/// default whatever its tool format.
pub fn quip_default(entries: &[CatalogEntry], untested: bool) -> QuipDefault<'_> {
    let codex = default_model(entries, Some(false)).api;
    if untested || codex.is_none_or(CatalogEntry::is_drivable) {
        return QuipDefault {
            model: codex,
            replaced: None,
        };
    }
    let mut sorted: Vec<&CatalogEntry> = entries.iter().filter(|e| e.is_drivable()).collect();
    sorted.sort_by_key(|entry| entry.priority.unwrap_or(i64::MAX));
    let model = sorted
        .iter()
        .copied()
        .find(|entry| entry.is_listed() && entry.in_api())
        .or_else(|| sorted.first().copied());
    QuipDefault {
        model,
        replaced: codex.filter(|_| model.is_some()),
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
