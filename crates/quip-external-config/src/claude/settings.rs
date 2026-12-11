//! Claude Code settings layers, read through an allowlist.
//!
//! Only the keys below are deserialized. Every other key, including every
//! credential-bearing `env` entry and unknown keys, is skipped with
//! `serde::de::IgnoredAny`, so its value is never copied out of the input
//! buffer. `apiKeyHelper` is checked for presence and type only, except by
//! the `credentials` feature's pass, which reads the command into a secret.
//!
//! A layer is applied or dropped as Claude Code 2.1.340 does
//! (`fixtures/claude-2.1.340/settings-layers.json`): a syntax error, a top
//! level that is not an object, or a wrong type on `model`,
//! `availableModels`, `apiKeyHelper` or `env` drops the whole file. Other
//! keys are lenient: Quip drops a wrong-typed value and reports it. An `env`
//! value that is not a string becomes the string Node's `process.env` makes
//! of it (JavaScript's `String(value)`), as in Claude Code; one that is null,
//! an object or an array is also reported. When a key appears twice, the last one wins, as
//! in JavaScript.

use crate::{
    ConfigError, ConfigErrorKind, EnvView, FileKind, Fs, Notice, PathLabel, Platform, ReadError,
    guidance, home_dir,
};
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
};

/// The `env` names the non-credential views read: model names, the window,
/// output, effort and caching knobs, and the provider switches.
pub const ENV_ALLOWLIST: &[&str] = &[
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_CUSTOM_MODEL_OPTION",
    "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
    "CLAUDE_CODE_DISABLE_1M_CONTEXT",
    "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
    "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
    "CLAUDE_CODE_EFFORT_LEVEL",
    "CLAUDE_CODE_PROMPT_CACHE_TTL",
    "CLAUDE_CODE_API_KEY_HELPER_TTL_MS",
    "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "DISABLE_AUTO_COMPACT",
    "DISABLE_PROMPT_CACHING",
    "DISABLE_PROMPT_CACHING_OPUS",
    "DISABLE_PROMPT_CACHING_SONNET",
    "DISABLE_PROMPT_CACHING_HAIKU",
    "DISABLE_PROMPT_CACHING_FABLE",
    "DISABLE_PROMPT_CACHING_MYTHOS",
];

/// Settings files larger than this are reported and skipped.
pub const MAX_SETTINGS_BYTES: u64 = 4 * 1024 * 1024;

const MANAGED_MACOS: &str = "/Library/Application Support/ClaudeCode/managed-settings.json";
const MANAGED_LINUX: &str = "/etc/claude-code/managed-settings.json";
const MANAGED_DROP_INS_MACOS: &str = "/Library/Application Support/ClaudeCode/managed-settings.d";
const MANAGED_DROP_INS_LINUX: &str = "/etc/claude-code/managed-settings.d";
/// The macOS managed-preferences domain, device-level and per user.
const MANAGED_PREFERENCES_DIR: &str = "/Library/Managed Preferences";
const MANAGED_PREFERENCES_FILE: &str = "com.anthropic.claudecode.plist";

/// The allowlisted contents of one settings file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeSettingsView {
    /// Allowlisted `env` entries. An empty string is kept: it removes the
    /// variable when the effective environment is built.
    pub env: BTreeMap<&'static str, String>,
    pub model: Option<String>,
    pub auto_compact_window: Option<u64>,
    pub available_models: Option<Vec<String>>,
    /// Whether the file sets `apiKeyHelper`. Only the credential pass reads
    /// the command, into a secret (`SecretEnv`).
    pub api_key_helper: bool,
    pub force_login_method: Option<LoginMethod>,
    /// `allowedProviders`, as labels (see [`plain_label`]).
    pub allowed_providers: Option<Vec<String>>,
    /// `cleanupPeriodDays`, which a Claude-session step's overlay keeps so
    /// that Claude Code's housekeeping of the user's transcripts doesn't
    /// change (CT §14.3). A wrong type reads as unset.
    pub cleanup_period_days: Option<u64>,
    /// The `enabledPlugins` entries set to `true` (plugin ids, such as
    /// `formatter@market`): a Claude-session step that loads user settings
    /// turns them off (CT §3.4). A wrong type reads as none.
    pub enabled_plugins: Vec<String>,
    /// Whether the file sets a non-empty `hooks` object. Managed hooks run
    /// in a Claude-session step whatever its overlay says (CT §5.6), so
    /// doctor names them; no hook is read.
    pub hooks: bool,
}

/// `forceLoginMethod`: Claude Code accepts `claudeai` and `console`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginMethod {
    ClaudeAi,
    Console,
    /// Any other string, which Claude Code ignores.
    Other,
}

impl LoginMethod {
    pub fn label(self) -> &'static str {
        match self {
            Self::ClaudeAi => "claudeai",
            Self::Console => "console",
            Self::Other => "<other>",
        }
    }
}

/// A value shown as is only when it is a plain identifier
/// (`^[A-Za-z0-9._-]{1,64}$`); anything else shows as `<other>`.
pub fn plain_label(value: &str) -> String {
    let plain = (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if plain {
        value.to_owned()
    } else {
        "<other>".to_owned()
    }
}

/// A parsed file and the allowlisted keys whose values had the wrong type.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedSettings {
    pub view: ClaudeSettingsView,
    pub problems: Vec<ConfigError>,
}

/// Parses one settings file. A syntax error, a top level that is not an
/// object, or a wrong type on `model`, `availableModels`, `apiKeyHelper` or
/// `env` rejects the whole file, as Claude Code does. A wrong type on another
/// allowlisted key drops that value and is reported. An allowlisted `env`
/// entry that is null, an object or an array is converted as Claude Code
/// converts it, and reported.
pub fn parse(bytes: &[u8], file: &PathLabel) -> Result<ParsedSettings, ConfigError> {
    parse_into(bytes, file, Sink::default())
}

/// Credential `env` entries go here during a parse (`credentials` feature).
/// Without the feature, or with `None`, credential names are skipped unread.
#[cfg(feature = "credentials")]
type Sink<'a> = Option<&'a mut super::credentials::SecretEnv>;
#[cfg(not(feature = "credentials"))]
type Sink<'a> = std::marker::PhantomData<&'a ()>;

#[cfg(feature = "credentials")]
fn reborrow<'a>(sink: &'a mut Sink<'_>) -> Sink<'a> {
    sink.as_deref_mut()
}
#[cfg(not(feature = "credentials"))]
fn reborrow<'a>(_: &'a mut Sink<'_>) -> Sink<'a> {
    std::marker::PhantomData
}

fn parse_into(
    bytes: &[u8],
    file: &PathLabel,
    secrets: Sink<'_>,
) -> Result<ParsedSettings, ConfigError> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let mut wrong = Vec::new();
    let mut rejected = Vec::new();
    let view = RootSeed {
        wrong: &mut wrong,
        rejected: &mut rejected,
        secrets,
    }
    .deserialize(&mut deserializer)
    .and_then(|view| deserializer.end().map(|()| view))
    .map_err(|error| ConfigError::from_json(file.clone(), &error))?;
    if let Some(key) = rejected.first() {
        return Err(ConfigError::new(
            file.clone(),
            ConfigErrorKind::WrongType {
                key_path: (*key).to_owned(),
            },
        ));
    }
    let problems = wrong
        .into_iter()
        .map(|key_path| ConfigError::new(file.clone(), ConfigErrorKind::WrongType { key_path }))
        .collect();
    Ok(ParsedSettings { view, problems })
}

/// Which settings layer a value came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeLayerKind {
    User,
    Managed,
}

impl ClaudeLayerKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::User => "user settings",
            Self::Managed => "managed settings",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeLayer {
    pub kind: ClaudeLayerKind,
    pub file: PathLabel,
    pub view: ClaudeSettingsView,
}

/// The user and managed layers. Project layers are never applied: `main`
/// has no project-trust decision yet, and a repository can inject settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeSettings {
    pub user: Option<ClaudeLayer>,
    pub managed: Option<ClaudeLayer>,
    /// Unreadable or invalid files (skipped) and wrong-typed keys (dropped).
    pub errors: Vec<ConfigError>,
    /// Layers whose file exists but is not applied, because it is unreadable,
    /// too large or invalid. Their errors are in `errors`.
    pub skipped: Vec<ClaudeLayerKind>,
}

impl ClaudeSettings {
    /// Reads `<config dir>/settings.json` and the platform's managed file.
    pub fn load(fs: &dyn Fs, config_dir: &Path, platform: Platform, env: &EnvView) -> Self {
        let home = home_dir(env);
        let mut settings = Self::default();
        for (kind, path) in layer_paths(config_dir, platform) {
            let layer = load_layer(
                fs,
                &path,
                kind,
                home.as_deref(),
                &mut settings,
                Sink::default(),
            );
            settings.set(kind, layer);
        }
        settings
    }

    /// [`Self::load`] that also reads each applied layer's credential `env`
    /// entries into secrets, in the same single read of each file.
    #[cfg(feature = "credentials")]
    pub fn load_with_secrets(
        fs: &dyn Fs,
        config_dir: &Path,
        platform: Platform,
        env: &EnvView,
    ) -> (Self, super::credentials::SecretLayers) {
        let home = home_dir(env);
        let mut settings = Self::default();
        let mut secrets = super::credentials::SecretLayers::default();
        for (kind, path) in layer_paths(config_dir, platform) {
            let mut layer_secrets = super::credentials::SecretEnv::default();
            let layer = load_layer(
                fs,
                &path,
                kind,
                home.as_deref(),
                &mut settings,
                Some(&mut layer_secrets),
            );
            if layer.is_some() {
                secrets.set(kind, layer_secrets);
            }
            settings.set(kind, layer);
        }
        (settings, secrets)
    }

    fn set(&mut self, kind: ClaudeLayerKind, layer: Option<ClaudeLayer>) {
        match kind {
            ClaudeLayerKind::User => self.user = layer,
            ClaudeLayerKind::Managed => self.managed = layer,
        }
    }

    /// The layers from lowest to highest precedence.
    pub fn layers(&self) -> impl Iterator<Item = &ClaudeLayer> {
        self.user.iter().chain(self.managed.iter())
    }

    /// The highest layer's `model`.
    pub fn model(&self) -> Option<(&str, ClaudeLayerKind)> {
        self.layers()
            .filter_map(|layer| layer.view.model.as_deref().map(|model| (model, layer.kind)))
            .last()
    }

    /// `autoCompactWindow` from the managed layer, else the user layer.
    pub fn auto_compact_window(&self) -> Option<(u64, ClaudeLayerKind)> {
        self.layers()
            .filter_map(|layer| {
                layer
                    .view
                    .auto_compact_window
                    .map(|value| (value, layer.kind))
            })
            .last()
    }

    /// The highest layer that sets `apiKeyHelper`. Claude Code ignores it
    /// while `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST` is set; pass that flag.
    pub fn api_key_helper(&self, managed_by_host: bool) -> Option<ClaudeLayerKind> {
        if managed_by_host {
            return None;
        }
        self.layers()
            .filter(|layer| layer.view.api_key_helper)
            .map(|layer| layer.kind)
            .last()
    }

    /// The highest layer's `availableModels`.
    pub fn available_models(&self) -> Option<(&[String], ClaudeLayerKind)> {
        self.layers()
            .filter_map(|layer| {
                layer
                    .view
                    .available_models
                    .as_deref()
                    .map(|models| (models, layer.kind))
            })
            .last()
    }

    /// `cleanupPeriodDays` from the managed layer, else the user layer.
    pub fn cleanup_period_days(&self) -> Option<u64> {
        self.layers()
            .filter_map(|layer| layer.view.cleanup_period_days)
            .last()
    }

    /// Whether managed settings define hooks (CT §5.6).
    pub fn managed_hooks(&self) -> bool {
        self.managed.as_ref().is_some_and(|layer| layer.view.hooks)
    }

    /// The plugins user settings enable (CT §3.4).
    pub fn enabled_plugins(&self) -> &[String] {
        self.user
            .as_ref()
            .map_or(&[], |layer| layer.view.enabled_plugins.as_slice())
    }

    /// The highest layer's `forceLoginMethod`.
    pub fn force_login_method(&self) -> Option<(LoginMethod, ClaudeLayerKind)> {
        self.layers()
            .filter_map(|layer| {
                layer
                    .view
                    .force_login_method
                    .map(|method| (method, layer.kind))
            })
            .last()
    }

    /// The highest layer's `allowedProviders`.
    pub fn allowed_providers(&self) -> Option<(&[String], ClaudeLayerKind)> {
        self.layers()
            .filter_map(|layer| {
                layer
                    .view
                    .allowed_providers
                    .as_deref()
                    .map(|providers| (providers, layer.kind))
            })
            .last()
    }
}

/// Claude Code's managed settings file for `platform`.
pub fn managed_settings_path(platform: Platform) -> &'static str {
    match platform {
        Platform::MacOs => MANAGED_MACOS,
        Platform::Linux => MANAGED_LINUX,
    }
}

/// The layers' files, lowest precedence first.
fn layer_paths(config_dir: &Path, platform: Platform) -> [(ClaudeLayerKind, PathBuf); 2] {
    [
        (ClaudeLayerKind::User, config_dir.join("settings.json")),
        (
            ClaudeLayerKind::Managed,
            PathBuf::from(managed_settings_path(platform)),
        ),
    ]
}

/// The managed-settings drop-in folder for `platform`.
pub fn managed_drop_ins_path(platform: Platform) -> &'static str {
    match platform {
        Platform::MacOs => MANAGED_DROP_INS_MACOS,
        Platform::Linux => MANAGED_DROP_INS_LINUX,
    }
}

fn load_layer(
    fs: &dyn Fs,
    path: &Path,
    kind: ClaudeLayerKind,
    home: Option<&Path>,
    settings: &mut ClaudeSettings,
    secrets: Sink<'_>,
) -> Option<ClaudeLayer> {
    let file = PathLabel::new(path, home);
    let bytes = match fs.read(path, MAX_SETTINGS_BYTES) {
        Ok(bytes) => bytes,
        Err(ReadError::NotFound) => return None,
        Err(error) => {
            settings.errors.push(read_error(file, error));
            settings.skipped.push(kind);
            return None;
        }
    };
    match parse_into(&bytes, &file, secrets) {
        Ok(parsed) => {
            settings.errors.extend(parsed.problems);
            Some(ClaudeLayer {
                kind,
                file,
                view: parsed.view,
            })
        }
        Err(error) => {
            settings.errors.push(error);
            settings.skipped.push(kind);
            None
        }
    }
}

/// Notices for Claude Code configuration Quip sees but does not apply:
/// macOS managed preferences and the managed-settings drop-in folder (both
/// unread), `forceLoginMethod`, `allowedProviders`, and
/// `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST`. The texts hold labels only.
pub fn hints(
    fs: &dyn Fs,
    settings: &ClaudeSettings,
    platform: Platform,
    snapshot: &EnvView,
) -> Vec<Notice> {
    let mut notices = Vec::new();
    let mut may_apply = |path: PathBuf, expected: FileKind| {
        if fs.kind(&path).is_ok_and(|kind| kind == expected) {
            notices.push(Notice {
                code: guidance::CLAUDE_MANAGED_MAY_APPLY.code,
                text: guidance::CLAUDE_MANAGED_MAY_APPLY
                    .render(&[("source", crate::label(&path, snapshot).as_str())]),
            });
        }
    };
    if platform == Platform::MacOs {
        let dir = Path::new(MANAGED_PREFERENCES_DIR);
        may_apply(dir.join(MANAGED_PREFERENCES_FILE), FileKind::File);
        if let Some(user) = snapshot
            .get("USER")
            .filter(|user| !user.is_empty() && plain_label(user) == *user)
        {
            may_apply(
                dir.join(user).join(MANAGED_PREFERENCES_FILE),
                FileKind::File,
            );
        }
    }
    may_apply(
        PathBuf::from(managed_drop_ins_path(platform)),
        FileKind::Directory,
    );
    if let Some((method, layer)) = settings.force_login_method() {
        notices.push(Notice {
            code: guidance::CLAUDE_FORCE_LOGIN_METHOD.code,
            text: guidance::CLAUDE_FORCE_LOGIN_METHOD
                .render(&[("layer", layer.label()), ("value", method.label())]),
        });
    }
    if let Some((providers, layer)) = settings.allowed_providers() {
        notices.push(Notice {
            code: guidance::CLAUDE_ALLOWED_PROVIDERS.code,
            text: guidance::CLAUDE_ALLOWED_PROVIDERS
                .render(&[("layer", layer.label()), ("list", &providers.join(", "))]),
        });
    }
    if super::env::managed_by_host(snapshot) {
        notices.push(Notice {
            code: guidance::CLAUDE_MANAGED_BY_HOST.code,
            text: guidance::CLAUDE_MANAGED_BY_HOST.text.to_owned(),
        });
    }
    notices
}

pub(crate) fn read_error(file: PathLabel, error: ReadError) -> ConfigError {
    let kind = match error {
        ReadError::TooLarge => ConfigErrorKind::TooLarge,
        ReadError::NotAFile => ConfigErrorKind::Unreadable(std::io::ErrorKind::InvalidInput),
        ReadError::NotFound => ConfigErrorKind::Unreadable(std::io::ErrorKind::NotFound),
        ReadError::Io(kind) => ConfigErrorKind::Unreadable(kind),
    };
    ConfigError::new(file, kind)
}

/// The notice for project settings files in `cwd` that hold keys Quip would
/// otherwise read (`env`, `model`, `autoCompactWindow` or `apiKeyHelper`).
/// Only the presence of those top-level keys is checked; no value is read.
pub fn project_notice(fs: &dyn Fs, cwd: &Path, env: &EnvView) -> Option<Notice> {
    let dir = cwd.join(".claude");
    let relevant = ["settings.json", "settings.local.json"].iter().any(|name| {
        fs.read(&dir.join(name), MAX_SETTINGS_BYTES)
            .ok()
            .is_some_and(|bytes| has_relevant_keys(&bytes))
    });
    relevant.then(|| Notice {
        code: guidance::CLAUDE_PROJECT_SETTINGS_IGNORED.code,
        text: guidance::CLAUDE_PROJECT_SETTINGS_IGNORED
            .render(&[("dir", crate::label(cwd, env).as_str())]),
    })
}

fn has_relevant_keys(bytes: &[u8]) -> bool {
    struct Presence;
    impl<'de> Visitor<'de> for Presence {
        type Value = bool;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a settings object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
            let mut found = false;
            while let Some(key) = map.next_key_seed(RootKeySeed)? {
                found |= matches!(
                    key,
                    RootKey::Env
                        | RootKey::Model
                        | RootKey::AutoCompactWindow
                        | RootKey::ApiKeyHelper
                );
                map.next_value::<IgnoredAny>()?;
            }
            Ok(found)
        }
    }
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    deserializer.deserialize_map(Presence).unwrap_or(false)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RootKey {
    Env,
    Model,
    AutoCompactWindow,
    AvailableModels,
    ApiKeyHelper,
    ForceLoginMethod,
    AllowedProviders,
    CleanupPeriodDays,
    EnabledPlugins,
    Hooks,
    Other,
}

impl RootKey {
    fn name(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::Model => "model",
            Self::AutoCompactWindow => "autoCompactWindow",
            Self::AvailableModels => "availableModels",
            Self::ApiKeyHelper => "apiKeyHelper",
            Self::ForceLoginMethod => "forceLoginMethod",
            Self::AllowedProviders => "allowedProviders",
            Self::CleanupPeriodDays => "cleanupPeriodDays",
            Self::EnabledPlugins => "enabledPlugins",
            Self::Hooks => "hooks",
            Self::Other => "",
        }
    }
}

struct RootKeySeed;

impl<'de> DeserializeSeed<'de> for RootKeySeed {
    type Value = RootKey;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<RootKey, D::Error> {
        deserializer.deserialize_str(KeyVisitor(|key: &str| match key {
            "env" => RootKey::Env,
            "model" => RootKey::Model,
            "autoCompactWindow" => RootKey::AutoCompactWindow,
            "availableModels" => RootKey::AvailableModels,
            "apiKeyHelper" => RootKey::ApiKeyHelper,
            "forceLoginMethod" => RootKey::ForceLoginMethod,
            "allowedProviders" => RootKey::AllowedProviders,
            "cleanupPeriodDays" => RootKey::CleanupPeriodDays,
            "enabledPlugins" => RootKey::EnabledPlugins,
            "hooks" => RootKey::Hooks,
            _ => RootKey::Other,
        }))
    }
}

/// Classifies a key without keeping it.
struct KeyVisitor<F>(F);

impl<'de, F, T> Visitor<'de> for KeyVisitor<F>
where
    F: FnOnce(&str) -> T,
{
    type Value = T;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a key")
    }
    fn visit_str<E: de::Error>(self, key: &str) -> Result<T, E> {
        Ok((self.0)(key))
    }
}

struct RootSeed<'a> {
    wrong: &'a mut Vec<String>,
    /// Keys whose wrong type rejects the whole file. A later occurrence of
    /// the same key replaces the earlier one, so it clears the entry.
    rejected: &'a mut Vec<&'static str>,
    secrets: Sink<'a>,
}

impl<'de> DeserializeSeed<'de> for RootSeed<'_> {
    type Value = ClaudeSettingsView;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for RootSeed<'_> {
    type Value = ClaudeSettingsView;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a settings object")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut view = ClaudeSettingsView::default();
        while let Some(key) = map.next_key_seed(RootKeySeed)? {
            if key == RootKey::Other {
                map.next_value::<IgnoredAny>()?;
                continue;
            }
            let name = key.name();
            self.rejected.retain(|rejected| *rejected != name);
            self.wrong.retain(|wrong| wrong != name);
            let valid = match key {
                RootKey::Env => {
                    // The last `env` object wins, as in JavaScript.
                    view.env.clear();
                    #[cfg(feature = "credentials")]
                    if let Some(secrets) = self.secrets.as_deref_mut() {
                        secrets.clear();
                    }
                    self.wrong.retain(|wrong| !wrong.starts_with("env."));
                    map.next_value_seed(EnvSeed {
                        env: &mut view.env,
                        wrong: self.wrong,
                        secrets: reborrow(&mut self.secrets),
                    })?
                }
                RootKey::Model => match map.next_value::<serde_json::Value>()? {
                    serde_json::Value::String(model) => {
                        view.model = Some(model);
                        true
                    }
                    _ => false,
                },
                RootKey::AvailableModels => {
                    view.available_models = match map.next_value::<serde_json::Value>()? {
                        serde_json::Value::Array(items) => items
                            .into_iter()
                            .map(|item| match item {
                                serde_json::Value::String(model) => Some(model),
                                _ => None,
                            })
                            .collect::<Option<Vec<_>>>(),
                        _ => None,
                    };
                    view.available_models.is_some()
                }
                RootKey::ApiKeyHelper => {
                    view.api_key_helper = read_helper(&mut self.secrets, &mut map)?;
                    view.api_key_helper
                }
                RootKey::AutoCompactWindow => {
                    view.auto_compact_window = match map.next_value::<serde_json::Value>()? {
                        serde_json::Value::Number(number) => number.as_u64(),
                        _ => None,
                    };
                    if view.auto_compact_window.is_none() {
                        self.wrong.push(name.into());
                    }
                    true
                }
                RootKey::ForceLoginMethod => {
                    view.force_login_method = match map.next_value::<serde_json::Value>()? {
                        serde_json::Value::String(method) => Some(match method.as_str() {
                            "claudeai" => LoginMethod::ClaudeAi,
                            "console" => LoginMethod::Console,
                            _ => LoginMethod::Other,
                        }),
                        _ => None,
                    };
                    if view.force_login_method.is_none() {
                        self.wrong.push(name.into());
                    }
                    true
                }
                RootKey::AllowedProviders => {
                    view.allowed_providers = match map.next_value::<serde_json::Value>()? {
                        serde_json::Value::Array(items) => items
                            .iter()
                            .map(|item| item.as_str().map(plain_label))
                            .collect::<Option<Vec<_>>>(),
                        _ => None,
                    };
                    if view.allowed_providers.is_none() {
                        self.wrong.push(name.into());
                    }
                    true
                }
                RootKey::CleanupPeriodDays => {
                    view.cleanup_period_days = match map.next_value::<serde_json::Value>()? {
                        serde_json::Value::Number(number) => number.as_u64(),
                        _ => None,
                    };
                    true
                }
                RootKey::EnabledPlugins => {
                    view.enabled_plugins = match map.next_value::<serde_json::Value>()? {
                        serde_json::Value::Object(plugins) => plugins
                            .into_iter()
                            .filter(|(plugin, enabled)| {
                                *enabled == serde_json::Value::Bool(true)
                                    && (1..=256).contains(&plugin.len())
                            })
                            .map(|(plugin, _)| plugin)
                            .take(256)
                            .collect(),
                        _ => Vec::new(),
                    };
                    true
                }
                RootKey::Hooks => {
                    view.hooks = matches!(
                        map.next_value::<serde_json::Value>()?,
                        serde_json::Value::Object(hooks) if !hooks.is_empty()
                    );
                    true
                }
                RootKey::Other => true,
            };
            if !valid {
                self.rejected.push(name);
            }
        }
        Ok(view)
    }
}

/// Reads `apiKeyHelper`: whether it is a string, and for the credential
/// pass the command itself, into a secret. A later key replaces an earlier
/// one, and a wrong type leaves none.
#[cfg(feature = "credentials")]
fn read_helper<'de, A: MapAccess<'de>>(sink: &mut Sink<'_>, map: &mut A) -> Result<bool, A::Error> {
    let Some(secrets) = sink.as_deref_mut() else {
        return map.next_value_seed(StringPresence);
    };
    let helper = map.next_value_seed(HelperSeed)?;
    let present = helper.is_some();
    secrets.set_helper(helper);
    Ok(present)
}
#[cfg(not(feature = "credentials"))]
fn read_helper<'de, A: MapAccess<'de>>(_: &mut Sink<'_>, map: &mut A) -> Result<bool, A::Error> {
    map.next_value_seed(StringPresence)
}

/// A string read straight into a secret; any other value is skipped unread.
#[cfg(feature = "credentials")]
struct HelperSeed;

#[cfg(feature = "credentials")]
impl<'de> DeserializeSeed<'de> for HelperSeed {
    type Value = Option<crate::Secret>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

#[cfg(feature = "credentials")]
impl<'de> Visitor<'de> for HelperSeed {
    type Value = Option<crate::Secret>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a string")
    }
    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Some(crate::Secret::new(value)))
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

/// Whether a value is a string, without keeping it.
struct StringPresence;

impl<'de> DeserializeSeed<'de> for StringPresence {
    type Value = bool;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<bool, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for StringPresence {
    type Value = bool;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a string")
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<bool, E> {
        Ok(true)
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<bool, E> {
        Ok(false)
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<bool, E> {
        Ok(false)
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<bool, E> {
        Ok(false)
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<bool, E> {
        Ok(false)
    }
    fn visit_unit<E: de::Error>(self) -> Result<bool, E> {
        Ok(false)
    }
    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<bool, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(false)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(false)
    }
}

struct EnvSeed<'a> {
    env: &'a mut BTreeMap<&'static str, String>,
    wrong: &'a mut Vec<String>,
    secrets: Sink<'a>,
}

impl<'de> DeserializeSeed<'de> for EnvSeed<'_> {
    /// Whether the value was an object.
    type Value = bool;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<bool, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for EnvSeed<'_> {
    type Value = bool;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an env object")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<bool, A::Error> {
        #[cfg(feature = "credentials")]
        let credentials = self.secrets.is_some();
        #[cfg(not(feature = "credentials"))]
        let credentials = false;
        while let Some(key) = map.next_key_seed(EnvKeySeed { credentials })? {
            let name = match key {
                EnvKey::Allowed(name) => name,
                EnvKey::Credential(name) => {
                    store_secret(&mut self.secrets, name, &mut map, self.wrong)?;
                    continue;
                }
                EnvKey::Other => {
                    map.next_value::<IgnoredAny>()?;
                    continue;
                }
            };
            let path = format!("env.{name}");
            self.wrong.retain(|wrong| *wrong != path);
            // Claude Code converts every value to a string, null and objects
            // too ("null", "[object Object]"), so a lower layer's value never
            // comes back. Quip does the same and reports the odd shapes.
            let mut value = String::new();
            if !map.next_value_seed(JsString::new(&mut value))? {
                self.wrong.push(path);
            }
            self.env.insert(name, value);
        }
        Ok(true)
    }

    // Any other shape rejects the file. The value is discarded unread.
    fn visit_str<E: de::Error>(self, _: &str) -> Result<bool, E> {
        Ok(false)
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<bool, E> {
        Ok(false)
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<bool, E> {
        Ok(false)
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<bool, E> {
        Ok(false)
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<bool, E> {
        Ok(false)
    }
    fn visit_unit<E: de::Error>(self) -> Result<bool, E> {
        Ok(false)
    }
    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<bool, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(false)
    }
}

/// How an `env` name is read.
enum EnvKey {
    Allowed(&'static str),
    /// A credential name, produced only when a credential pass asked for it.
    Credential(&'static str),
    Other,
}

struct EnvKeySeed {
    credentials: bool,
}

impl<'de> DeserializeSeed<'de> for EnvKeySeed {
    type Value = EnvKey;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        let credentials = self.credentials;
        deserializer.deserialize_str(KeyVisitor(move |key: &str| {
            if let Some(name) = ENV_ALLOWLIST
                .iter()
                .copied()
                .find(|allowed| *allowed == key)
            {
                return EnvKey::Allowed(name);
            }
            match credential_name(key) {
                Some(name) if credentials => EnvKey::Credential(name),
                _ => EnvKey::Other,
            }
        }))
    }
}

#[cfg(feature = "credentials")]
fn credential_name(key: &str) -> Option<&'static str> {
    super::credentials::CREDENTIAL_ENV_NAMES
        .iter()
        .copied()
        .find(|name| *name == key)
}
#[cfg(not(feature = "credentials"))]
fn credential_name(_: &str) -> Option<&'static str> {
    None
}

/// Reads one credential `env` value straight into a secret, converted as
/// Claude Code converts it ([`JsString`]). Null, objects and arrays are
/// reported too.
#[cfg(feature = "credentials")]
fn store_secret<'de, A: MapAccess<'de>>(
    sink: &mut Sink<'_>,
    name: &'static str,
    map: &mut A,
    wrong: &mut Vec<String>,
) -> Result<(), A::Error> {
    let (secret, plain) = map.next_value_seed(super::credentials::SecretSeed)?;
    let Some(secrets) = sink.as_deref_mut() else {
        return Ok(());
    };
    let path = format!("env.{name}");
    wrong.retain(|wrong| *wrong != path);
    if !plain {
        wrong.push(path);
    }
    secrets.insert(name, secret);
    Ok(())
}
#[cfg(not(feature = "credentials"))]
fn store_secret<'de, A: MapAccess<'de>>(
    _: &mut Sink<'_>,
    _: &'static str,
    map: &mut A,
    _: &mut Vec<String>,
) -> Result<(), A::Error> {
    map.next_value::<IgnoredAny>().map(|_| ())
}

/// Appends the string Node's `process.env` makes of a JSON value, which is
/// JavaScript's `String(value)`: strings as they are, booleans as `true` or
/// `false`, numbers as [`js_number`] writes them, null as `null`, an object
/// as `[object Object]`, and an array as its elements joined with commas,
/// null elements empty. Claude Code 2.1.340 was seen to set `null` and
/// `[object Object]`; the array and number rules are Node's [A: not probed
/// with Claude Code]. Gives whether the value was a string, number or
/// boolean.
pub(crate) struct JsString<'a> {
    out: &'a mut String,
    /// Inside an array, where null is the empty string.
    in_array: bool,
}

impl<'a> JsString<'a> {
    pub(crate) fn new(out: &'a mut String) -> Self {
        Self {
            out,
            in_array: false,
        }
    }
}

impl<'de> DeserializeSeed<'de> for JsString<'_> {
    type Value = bool;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<bool, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for JsString<'_> {
    type Value = bool;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_str<E: de::Error>(self, value: &str) -> Result<bool, E> {
        self.out.push_str(value);
        Ok(true)
    }
    fn visit_bool<E: de::Error>(self, value: bool) -> Result<bool, E> {
        self.out.push_str(if value { "true" } else { "false" });
        Ok(true)
    }
    fn visit_i64<E: de::Error>(self, value: i64) -> Result<bool, E> {
        // JavaScript numbers are doubles, so large integers round as there.
        self.visit_f64(value as f64)
    }
    fn visit_u64<E: de::Error>(self, value: u64) -> Result<bool, E> {
        self.visit_f64(value as f64)
    }
    fn visit_f64<E: de::Error>(self, value: f64) -> Result<bool, E> {
        self.out.push_str(&js_number(value));
        Ok(true)
    }
    fn visit_unit<E: de::Error>(self) -> Result<bool, E> {
        if !self.in_array {
            self.out.push_str("null");
        }
        Ok(false)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        self.out.push_str("[object Object]");
        Ok(false)
    }
    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<bool, A::Error> {
        let mut index = 0;
        while seq
            .next_element_seed(JsElement {
                out: &mut *self.out,
                comma: index > 0,
            })?
            .is_some()
        {
            index += 1;
        }
        Ok(false)
    }
}

/// One array element, after a comma unless it is the first.
struct JsElement<'a> {
    out: &'a mut String,
    comma: bool,
}

impl<'de> DeserializeSeed<'de> for JsElement<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        if self.comma {
            self.out.push(',');
        }
        deserializer
            .deserialize_any(JsString {
                out: self.out,
                in_array: true,
            })
            .map(|_| ())
    }
}

/// A number as JavaScript's `String(number)` writes it: the shortest digits
/// that read back as the same double, `300000` rather than `300000.0`,
/// `0.000001` but `1e-7`, and `1e+21` from 10^21 up.
pub(crate) fn js_number(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    let sign = if value < 0.0 { "-" } else { "" };
    // Rust's `{:e}` gives the same shortest digits: `d[.ddd]e<exponent>`.
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("`{:e}` always writes an exponent");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let exponent: i32 = exponent.parse().expect("`{:e}` writes an integer exponent");
    // value = 0.digits * 10^point, as ECMA-262's Number::toString names it.
    let count = digits.len() as i32;
    let point = exponent + 1;
    let body = if count <= point && point <= 21 {
        format!("{digits}{}", "0".repeat((point - count) as usize))
    } else if 0 < point && point <= 21 {
        let (whole, fraction) = digits.split_at(point as usize);
        format!("{whole}.{fraction}")
    } else if -6 < point && point <= 0 {
        format!("0.{}{digits}", "0".repeat((-point) as usize))
    } else {
        let (first, rest) = digits.split_at(1);
        let rest = if rest.is_empty() {
            String::new()
        } else {
            format!(".{rest}")
        };
        let sign = if point > 0 { "+" } else { "-" };
        format!("{first}{rest}e{sign}{}", (point - 1).abs())
    };
    format!("{sign}{body}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_print_as_javascript_prints_them() {
        // Node's `String(n)` for each value.
        for (value, expected) in [
            (1.0, "1"),
            (32000.0, "32000"),
            (3e5, "300000"),
            (1e21, "1e+21"),
            (123e19, "1.23e+21"),
            (1e20, "100000000000000000000"),
            (0.000001, "0.000001"),
            (1e-7, "1e-7"),
            (-0.0, "0"),
            (-1.5, "-1.5"),
            (12345678901234567890_u64 as f64, "12345678901234567000"),
            (9007199254740993_u64 as f64, "9007199254740992"),
            (0.1, "0.1"),
            (1.5e300, "1.5e+300"),
            (5e-324, "5e-324"),
            (123.456, "123.456"),
            (-2.5e-8, "-2.5e-8"),
        ] {
            assert_eq!(js_number(value), expected, "{value:e}");
        }
    }

    #[test]
    fn values_convert_as_node_process_env_converts_them() {
        // Node's `process.env.X = value` for each JSON value.
        for (json, expected, plain) in [
            (r#""text""#, "text", true),
            ("true", "true", true),
            ("1.0", "1", true),
            ("3e5", "300000", true),
            ("-0", "0", true),
            ("12345678901234567890", "12345678901234567000", true),
            ("null", "null", false),
            (r#"{"a": 1}"#, "[object Object]", false),
            (
                r#"["a", ["b", null], {}, true, 2.5]"#,
                "a,b,,[object Object],true,2.5",
                false,
            ),
            ("[]", "", false),
            ("[null]", "", false),
        ] {
            let mut out = String::new();
            let mut deserializer = serde_json::Deserializer::from_str(json);
            let was_plain = JsString::new(&mut out)
                .deserialize(&mut deserializer)
                .unwrap();
            assert_eq!((out.as_str(), was_plain), (expected, plain), "{json}");
        }
    }
}
