use super::{SettingsError, SettingsResult};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf, time::Duration};

const MAX_EXTENSIONS: usize = 16;
const MAX_ARGS: usize = 128;
const MAX_VALUE_BYTES: usize = 4096;
const DEFAULT_TIMEOUT_SECONDS: u64 = 60;
const MAX_TIMEOUT_SECONDS: u64 = 600;

/// `[extensions.NAME]` tables in the global settings file. Each name is also
/// the tool prefix `ext__NAME__`, so names use lowercase letters, digits, and
/// hyphens.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct ExtensionsSettings(pub BTreeMap<String, ExtensionSettings>);

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct ExtensionSettings {
    #[serde(default)]
    pub enabled: bool,
    /// Absolute path to the extension executable. Arguments are passed directly.
    pub command: PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Deadline for one tool call or command.
    #[serde(
        default = "default_timeout",
        skip_serializing_if = "is_default_timeout"
    )]
    pub timeout_seconds: u64,
}

fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_SECONDS
}

fn is_default_timeout(seconds: &u64) -> bool {
    *seconds == DEFAULT_TIMEOUT_SECONDS
}

impl ExtensionsSettings {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn validate(&self) -> SettingsResult<()> {
        if self.0.len() > MAX_EXTENSIONS {
            return Err(SettingsError::Invalid("too many configured extensions"));
        }
        for (name, extension) in &self.0 {
            quip_tools::extension::validate_extension_name(name).map_err(|_| {
                SettingsError::Invalid(
                    "extension names use 1 to 32 lowercase letters, digits, or hyphens",
                )
            })?;
            extension.validate()?;
        }
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&ExtensionSettings> {
        self.0.get(name)
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut ExtensionSettings> {
        self.0.get_mut(name)
    }

    pub fn insert(&mut self, name: impl Into<String>, extension: ExtensionSettings) {
        self.0.insert(name.into(), extension);
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &ExtensionSettings)> {
        self.0.iter()
    }
}

impl ExtensionSettings {
    pub fn new(command: impl Into<PathBuf>) -> Self {
        Self {
            enabled: false,
            command: command.into(),
            args: Vec::new(),
            timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
        }
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_seconds)
    }

    fn validate(&self) -> SettingsResult<()> {
        let command = self.command.as_os_str();
        if !self.command.is_absolute()
            || command.len() > MAX_VALUE_BYTES
            || command.as_encoded_bytes().contains(&0)
        {
            return Err(SettingsError::Invalid(
                "extension commands require a bounded absolute executable path",
            ));
        }
        if self.args.len() > MAX_ARGS
            || self
                .args
                .iter()
                .any(|arg| arg.len() > MAX_VALUE_BYTES || arg.contains('\0'))
        {
            return Err(SettingsError::Invalid(
                "extension arguments exceed their limits or contain NUL",
            ));
        }
        if !(1..=MAX_TIMEOUT_SECONDS).contains(&self.timeout_seconds) {
            return Err(SettingsError::Invalid(
                "extension timeout_seconds must be between 1 and 600",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{Settings, SettingsStore};

    const DOCUMENT: &str = r#"schema_version = 1
revision = 0

[execution]
mode = "journal_only"

# Greets people.
[extensions.hello]
enabled = false # keep this comment
command = "/opt/quip/hello-extension"
args = ["--quiet"]

[extensions.other]
command = "/opt/quip/other"
timeout_seconds = 5
"#;

    #[test]
    fn parses_validates_and_edits_without_losing_comments() {
        let settings = Settings::from_toml(DOCUMENT).unwrap();
        let hello = settings.extensions.get("hello").unwrap();
        assert!(!hello.enabled);
        assert_eq!(hello.args, ["--quiet"]);
        assert_eq!(hello.timeout_seconds, 60);
        assert_eq!(settings.extensions.get("other").unwrap().timeout_seconds, 5);

        let directory = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(directory.path().join("config")).unwrap();
        let created = store.initialize(Settings::default()).unwrap();
        let snapshot = store.update_document(&created.stamp, DOCUMENT).unwrap();
        let mut changed = snapshot.settings.clone();
        changed.extensions.get_mut("hello").unwrap().enabled = true;
        let saved = store.update(&snapshot.stamp, changed).unwrap();
        assert!(saved.toml.contains("# Greets people."));
        assert!(saved.toml.contains("enabled = true # keep this comment"));
        assert!(saved.toml.contains("timeout_seconds = 5"));
        assert!(saved.settings.extensions.get("hello").unwrap().enabled);
        assert_eq!(saved.settings.revision, snapshot.settings.revision + 1);
    }

    #[test]
    fn rejects_relative_commands_bad_names_and_unbounded_values() {
        for (replace, with) in [
            ("/opt/quip/hello-extension", "hello-extension"),
            ("[extensions.hello]", "[extensions.Hello]"),
            ("[extensions.hello]", "[extensions.under_score]"),
            ("timeout_seconds = 5", "timeout_seconds = 0"),
            ("timeout_seconds = 5", "timeout_seconds = 601"),
            (
                "args = [\"--quiet\"]",
                "args = [\"--quiet\"]\ncwd = \"/tmp\"",
            ),
        ] {
            let document = DOCUMENT.replace(replace, with);
            assert!(Settings::from_toml(&document).is_err(), "{with}");
        }
    }
}
