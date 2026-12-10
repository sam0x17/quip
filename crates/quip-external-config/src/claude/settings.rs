//! Claude Code settings layers, read through an allowlist.
//!
//! Only the keys below are deserialized. Every other key, including every
//! credential-bearing `env` entry, `apiKeyHelper` and unknown keys, is
//! skipped with `serde::de::IgnoredAny`, so its value is never copied out of
//! the input buffer.

use crate::{
    ConfigError, ConfigErrorKind, EnvView, Fs, Notice, PathLabel, Platform, ReadError, guidance,
    home_dir,
};
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
};

/// The `env` names the non-credential views read.
pub const ENV_ALLOWLIST: [&str; 10] = [
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
    "CLAUDE_CODE_DISABLE_1M_CONTEXT",
    "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
    "DISABLE_AUTO_COMPACT",
];

/// Settings files larger than this are reported and skipped.
pub const MAX_SETTINGS_BYTES: u64 = 4 * 1024 * 1024;

const MANAGED_MACOS: &str = "/Library/Application Support/ClaudeCode/managed-settings.json";
const MANAGED_LINUX: &str = "/etc/claude-code/managed-settings.json";

/// The allowlisted contents of one settings file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeSettingsView {
    /// Allowlisted `env` entries. An empty string is kept: it removes the
    /// variable when the effective environment is built.
    pub env: BTreeMap<&'static str, String>,
    pub model: Option<String>,
    pub auto_compact_window: Option<u64>,
    pub available_models: Option<Vec<String>>,
}

/// A parsed file and the allowlisted keys whose values had the wrong type.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedSettings {
    pub view: ClaudeSettingsView,
    pub problems: Vec<ConfigError>,
}

/// Parses one settings file. A syntax error rejects the whole file; a wrong
/// type on an allowlisted key drops that key and is reported.
pub fn parse(bytes: &[u8], file: &PathLabel) -> Result<ParsedSettings, ConfigError> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let mut wrong = Vec::new();
    let view = RootSeed { wrong: &mut wrong }
        .deserialize(&mut deserializer)
        .and_then(|view| deserializer.end().map(|()| view))
        .map_err(|error| ConfigError::from_json(file.clone(), &error))?;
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
}

impl ClaudeSettings {
    /// Reads `<config dir>/settings.json` and the platform's managed file.
    pub fn load(fs: &dyn Fs, config_dir: &Path, platform: Platform, env: &EnvView) -> Self {
        let home = home_dir(env);
        let mut settings = Self::default();
        let user = config_dir.join("settings.json");
        settings.user = load_layer(
            fs,
            &user,
            ClaudeLayerKind::User,
            home.as_deref(),
            &mut settings.errors,
        );
        let managed = PathBuf::from(managed_settings_path(platform));
        settings.managed = load_layer(
            fs,
            &managed,
            ClaudeLayerKind::Managed,
            home.as_deref(),
            &mut settings.errors,
        );
        settings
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
}

/// Claude Code's managed settings file for `platform`.
pub fn managed_settings_path(platform: Platform) -> &'static str {
    match platform {
        Platform::MacOs => MANAGED_MACOS,
        Platform::Linux => MANAGED_LINUX,
    }
}

fn load_layer(
    fs: &dyn Fs,
    path: &Path,
    kind: ClaudeLayerKind,
    home: Option<&Path>,
    errors: &mut Vec<ConfigError>,
) -> Option<ClaudeLayer> {
    let file = PathLabel::new(path, home);
    let bytes = match fs.read(path, MAX_SETTINGS_BYTES) {
        Ok(bytes) => bytes,
        Err(ReadError::NotFound) => return None,
        Err(error) => {
            errors.push(read_error(file, error));
            return None;
        }
    };
    match parse(&bytes, &file) {
        Ok(parsed) => {
            errors.extend(parsed.problems);
            Some(ClaudeLayer {
                kind,
                file,
                view: parsed.view,
            })
        }
        Err(error) => {
            errors.push(error);
            None
        }
    }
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
/// otherwise read (`env`, `model` or `autoCompactWindow`). Only the presence
/// of those top-level keys is checked; no value is read.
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
                    RootKey::Env | RootKey::Model | RootKey::AutoCompactWindow
                );
                map.next_value::<IgnoredAny>()?;
            }
            Ok(found)
        }
    }
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    deserializer.deserialize_map(Presence).unwrap_or(false)
}

#[derive(Clone, Copy)]
enum RootKey {
    Env,
    Model,
    AutoCompactWindow,
    AvailableModels,
    Other,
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

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut view = ClaudeSettingsView::default();
        while let Some(key) = map.next_key_seed(RootKeySeed)? {
            match key {
                RootKey::Env => map.next_value_seed(EnvSeed {
                    env: &mut view.env,
                    wrong: self.wrong,
                })?,
                RootKey::Model => {
                    view.model = match map.next_value::<serde_json::Value>()? {
                        serde_json::Value::String(model) => Some(model),
                        _ => {
                            self.wrong.push("model".into());
                            None
                        }
                    }
                }
                RootKey::AutoCompactWindow => {
                    view.auto_compact_window = match map.next_value::<serde_json::Value>()? {
                        serde_json::Value::Number(number) if number.as_u64().is_some() => {
                            number.as_u64()
                        }
                        _ => {
                            self.wrong.push("autoCompactWindow".into());
                            None
                        }
                    }
                }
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
                    if view.available_models.is_none() {
                        self.wrong.push("availableModels".into());
                    }
                }
                RootKey::Other => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(view)
    }
}

struct EnvSeed<'a> {
    env: &'a mut BTreeMap<&'static str, String>,
    wrong: &'a mut Vec<String>,
}

impl<'de> DeserializeSeed<'de> for EnvSeed<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for EnvSeed<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an env object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(name) = map.next_key_seed(EnvKeySeed)? {
            let Some(name) = name else {
                map.next_value::<IgnoredAny>()?;
                continue;
            };
            match map.next_value::<serde_json::Value>()? {
                serde_json::Value::String(value) => {
                    self.env.insert(name, value);
                }
                serde_json::Value::Number(number) => {
                    self.env.insert(name, number.to_string());
                }
                serde_json::Value::Bool(flag) => {
                    self.env.insert(name, flag.to_string());
                }
                _ => self.wrong.push(format!("env.{name}")),
            }
        }
        Ok(())
    }

    // Any other shape is the wrong type. The value is discarded unread.
    fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
        self.wrong.push("env".into());
        Ok(())
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        self.wrong.push("env".into());
        Ok(())
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        self.wrong.push("env".into());
        Ok(())
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
        self.wrong.push("env".into());
        Ok(())
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
        self.wrong.push("env".into());
        Ok(())
    }
    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        self.wrong.push("env".into());
        Ok(())
    }
    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        self.wrong.push("env".into());
        Ok(())
    }
}

struct EnvKeySeed;

impl<'de> DeserializeSeed<'de> for EnvKeySeed {
    type Value = Option<&'static str>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_str(KeyVisitor(|key: &str| {
            ENV_ALLOWLIST
                .iter()
                .copied()
                .find(|allowed| *allowed == key)
        }))
    }
}
