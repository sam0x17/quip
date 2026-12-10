//! Configuration errors that never carry source text.
//!
//! `toml_edit::TomlError` and `serde_json::Error` format the offending line
//! or value into their messages, and a malformed line can hold a credential.
//! They are reduced here to a file label, a line, a column and a kind; their
//! `Display`, `Debug` and `message()` are never used.

use crate::{SpawnError, guidance};
use serde::{Serialize, Serializer, ser::SerializeMap};
use std::{
    fmt, io,
    path::{Component, Path},
};

/// A path as shown to the user, with `HOME` shortened to `~`.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PathLabel(String);

impl PathLabel {
    pub fn new(path: &Path, home: Option<&Path>) -> Self {
        if let Some(home) = home.filter(|home| {
            home.is_absolute()
                && home
                    .components()
                    .any(|part| matches!(part, Component::Normal(_)))
        }) && let Ok(rest) = path.strip_prefix(home)
        {
            if rest.as_os_str().is_empty() {
                return Self("~".into());
            }
            return Self(format!("~/{}", rest.to_string_lossy()));
        }
        Self(path.to_string_lossy().into_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PathLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for PathLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl Serialize for PathLabel {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

/// A Codex profile name, printed only when it is a plain identifier
/// (`^[A-Za-z0-9._-]{1,64}$`); anything else prints as `<name>`.
#[derive(Clone, PartialEq, Eq)]
pub struct ProfileLabel(Option<String>);

impl ProfileLabel {
    pub fn new(name: &str) -> Self {
        let plain = (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
        Self(plain.then(|| name.to_owned()))
    }

    /// The name when it is printable, else `None`.
    pub fn name(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

impl fmt::Display for ProfileLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.as_deref().unwrap_or("<name>"))
    }
}

impl fmt::Debug for ProfileLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ProfileLabel({self})")
    }
}

/// One configuration problem. `line` and `column` are 1-based; 0 means the
/// position is unknown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub file: PathLabel,
    pub line: u32,
    pub column: u32,
    pub kind: ConfigErrorKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigErrorKind {
    InvalidToml,
    InvalidJson,
    UnexpectedEof,
    /// An allowlisted key holds a value of the wrong type. `key_path` names
    /// allowlisted keys only.
    WrongType {
        key_path: String,
    },
    DuplicateKey {
        key_path: String,
    },
    TooLarge,
    Unreadable(io::ErrorKind),
    /// An allowlisted command failed; `file` names the command.
    Command(SpawnError),
    /// A catalog parsed but held no usable model.
    NoModels,
    /// Codex 0.175 refuses to start with a top-level `profile = "x"` key, or
    /// with a selected profile that also has a legacy `[profiles.x]` table.
    CodexLegacyProfile {
        name: ProfileLabel,
    },
}

impl ConfigError {
    pub fn new(file: PathLabel, kind: ConfigErrorKind) -> Self {
        Self {
            file,
            line: 0,
            column: 0,
            kind,
        }
    }

    /// Positions an error at a byte offset into `source`.
    pub fn at_offset(file: PathLabel, source: &str, offset: usize, kind: ConfigErrorKind) -> Self {
        let (line, column) = line_column(source, offset);
        Self {
            file,
            line,
            column,
            kind,
        }
    }

    /// Reduces a TOML parse error to its position.
    pub fn from_toml(file: PathLabel, source: &str, error: &toml_edit::TomlError) -> Self {
        match error.span() {
            Some(span) => Self::at_offset(file, source, span.start, ConfigErrorKind::InvalidToml),
            None => Self::new(file, ConfigErrorKind::InvalidToml),
        }
    }

    /// Reduces a JSON error to its position and category.
    pub fn from_json(file: PathLabel, error: &serde_json::Error) -> Self {
        let kind = match error.classify() {
            serde_json::error::Category::Eof => ConfigErrorKind::UnexpectedEof,
            serde_json::error::Category::Syntax => ConfigErrorKind::InvalidJson,
            serde_json::error::Category::Data => ConfigErrorKind::WrongType {
                key_path: "(top level)".into(),
            },
            serde_json::error::Category::Io => {
                ConfigErrorKind::Unreadable(error.io_error_kind().unwrap_or(io::ErrorKind::Other))
            }
        };
        Self {
            file,
            line: saturate(error.line()),
            column: saturate(error.column()),
            kind,
        }
    }

    /// The stable reason code for errors that block a target.
    pub fn reason(&self) -> Option<&'static str> {
        match self.kind {
            ConfigErrorKind::CodexLegacyProfile { .. } => Some(guidance::CODEX_LEGACY_PROFILE.code),
            _ => None,
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let ConfigErrorKind::CodexLegacyProfile { name } = &self.kind {
            let name = name.to_string();
            return f.write_str(&guidance::CODEX_LEGACY_PROFILE.render(&[
                ("file", self.file.as_str()),
                ("name", &name),
                ("CODEX_HOME", "$CODEX_HOME"),
            ]));
        }
        if self.line > 0 {
            write!(
                f,
                "{} line {}, column {}: ",
                self.file, self.line, self.column
            )?;
        } else {
            write!(f, "{}: ", self.file)?;
        }
        f.write_str(&self.kind.describe())
    }
}

impl std::error::Error for ConfigError {}

impl ConfigErrorKind {
    fn tag(&self) -> &'static str {
        match self {
            Self::InvalidToml => "invalid_toml",
            Self::InvalidJson => "invalid_json",
            Self::UnexpectedEof => "unexpected_eof",
            Self::WrongType { .. } => "wrong_type",
            Self::DuplicateKey { .. } => "duplicate_key",
            Self::TooLarge => "too_large",
            Self::Unreadable(_) => "unreadable",
            Self::Command(_) => "command_failed",
            Self::NoModels => "no_models",
            Self::CodexLegacyProfile { .. } => "codex_legacy_profile",
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::InvalidToml => "invalid TOML".into(),
            Self::InvalidJson => "invalid JSON".into(),
            Self::UnexpectedEof => "unexpected end of file".into(),
            Self::WrongType { key_path } => format!("`{key_path}` has the wrong type"),
            Self::DuplicateKey { key_path } => format!("duplicate key `{key_path}`"),
            Self::TooLarge => "the file is too large".into(),
            Self::Unreadable(kind) => format!("unreadable ({kind})"),
            Self::Command(error) => error.to_string(),
            Self::NoModels => "no usable model".into(),
            Self::CodexLegacyProfile { name } => format!("legacy profile \"{name}\""),
        }
    }
}

impl Serialize for ConfigError {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("file", &self.file)?;
        if self.line > 0 {
            map.serialize_entry("line", &self.line)?;
            map.serialize_entry("column", &self.column)?;
        }
        map.serialize_entry("kind", self.kind.tag())?;
        match &self.kind {
            ConfigErrorKind::WrongType { key_path }
            | ConfigErrorKind::DuplicateKey { key_path } => {
                map.serialize_entry("key_path", key_path)?;
            }
            ConfigErrorKind::CodexLegacyProfile { name } => {
                map.serialize_entry("profile", &name.to_string())?;
            }
            _ => {}
        }
        if let Some(reason) = self.reason() {
            map.serialize_entry("reason", reason)?;
        }
        map.serialize_entry("message", &self.to_string())?;
        map.end()
    }
}

/// Problems finding a tool's configuration directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HomeError {
    /// Neither the tool's variable nor an absolute `HOME` is set.
    NoHome { variable: &'static str },
    /// `CODEX_HOME` is set but names no directory. Codex refuses to start too.
    CodexHomeMissing { path: PathLabel },
}

impl HomeError {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::NoHome { .. } => "home.unset",
            Self::CodexHomeMissing { .. } => guidance::CODEX_HOME_MISSING.code,
        }
    }
}

impl fmt::Display for HomeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoHome { variable } => {
                write!(
                    f,
                    "HOME is not set to an absolute path and {variable} is not set"
                )
            }
            Self::CodexHomeMissing { path } => {
                f.write_str(&guidance::CODEX_HOME_MISSING.render(&[("path", path.as_str())]))
            }
        }
    }
}

impl std::error::Error for HomeError {}

/// The 1-based line and character column of a byte offset.
fn line_column(source: &str, offset: usize) -> (u32, u32) {
    let mut end = offset.min(source.len());
    while !source.is_char_boundary(end) {
        end -= 1;
    }
    let before = &source[..end];
    let line = before.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let start = before.rfind('\n').map_or(0, |index| index + 1);
    let column = before[start..].chars().count() + 1;
    (saturate(line), saturate(column))
}

fn saturate(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn labels_shorten_home_only_at_a_component_boundary() {
        let home = PathBuf::from("/home/u");
        assert_eq!(
            PathLabel::new(Path::new("/home/u/.codex/config.toml"), Some(&home)).as_str(),
            "~/.codex/config.toml"
        );
        assert_eq!(
            PathLabel::new(Path::new("/home/u"), Some(&home)).as_str(),
            "~"
        );
        assert_eq!(
            PathLabel::new(Path::new("/home/user2/x"), Some(&home)).as_str(),
            "/home/user2/x"
        );
        assert_eq!(
            PathLabel::new(Path::new("/etc/codex"), Some(Path::new("/"))).as_str(),
            "/etc/codex"
        );
    }

    #[test]
    fn profile_labels_mask_names_that_are_not_plain() {
        assert_eq!(ProfileLabel::new("work.v2_x-1").to_string(), "work.v2_x-1");
        assert_eq!(ProfileLabel::new("has space").to_string(), "<name>");
        assert_eq!(ProfileLabel::new("").to_string(), "<name>");
        assert_eq!(ProfileLabel::new(&"a".repeat(65)).to_string(), "<name>");
        assert_eq!(ProfileLabel::new("sk-ant\u{1b}[31m").name(), None);
    }

    #[test]
    fn offsets_become_one_based_character_positions() {
        let source = "a = 1\nbé = \"x\n";
        assert_eq!(line_column(source, 0), (1, 1));
        assert_eq!(line_column(source, 6), (2, 1));
        assert_eq!(line_column(source, 10), (2, 4));
        // Inside a multi-byte character: the column of that character.
        assert_eq!(line_column(source, 8), (2, 2));
        assert_eq!(line_column(source, 999), (3, 1));
    }
}
