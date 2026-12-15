//! Bounded discovery of textual skills, followed by explicit loading.
//!
//! Discovery reads frontmatter, not instruction bodies. Its small metadata index
//! still consumes model context when advertised. Loading does not execute hooks,
//! expand permissions, or promote skill text above the user's instructions.

mod builtin;
mod command;
mod discovery;
mod files;
mod ignores;
mod metadata;
mod plugins;
mod prompt;
#[cfg(feature = "native")]
mod tool;

pub use prompt::load_skill_definition;

const RESOURCE_HINT: &str = " Pass quip-resource:// paths directly to read, ls, find or grep, keeping the prefix when following relative references.";
#[cfg(feature = "native")]
pub use tool::ActiveSkill;

pub use builtin::{
    BUILTIN_SKILLS, BUILTIN_SKILLS_VERSION, BuiltinFile, BuiltinSkill, MaterializedSkills,
    builtin_root, materialize_builtin,
};
pub use command::{body, invocation_text};
pub use discovery::{
    discover, discover_selected, discover_with_cancellation, discover_with_labels,
    validate_launch_registry, validate_launch_roots,
};
use files::Fingerprint;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct SkillSettings {
    pub enabled: bool,
    pub codex: bool,
    pub claude: bool,
    pub claude_plugins: bool,
    /// Search the user roots, the `skills` directories of
    /// [`SkillPaths::quip_config`] and [`SkillPaths::compat_agent`], and
    /// `~/.agents/skills`.
    pub user: bool,
    /// Search the project roots of [`SkillPaths::cwd`]: its `.quip/skills`
    /// and the legacy project directory's `skills`, and `.agents/skills` in
    /// it and each ancestor up to the Git root.
    pub project: bool,
    /// Search [`SkillPaths::builtin`], the skills shipped with Quip.
    pub builtin: bool,
    /// In descending precedence. Absolute paths or `~/...` are accepted.
    pub additional_dirs: Vec<PathBuf>,
    pub disabled_skills: Vec<String>,
}

impl Default for SkillSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            codex: true,
            claude: true,
            claude_plugins: true,
            user: true,
            project: true,
            builtin: true,
            additional_dirs: Vec::new(),
            disabled_skills: Vec::new(),
        }
    }
}

/// Paths are supplied by the caller. No process environment is consulted.
#[derive(Clone, Debug)]
pub struct SkillPaths {
    pub home: PathBuf,
    pub codex: PathBuf,
    pub claude: PathBuf,
    /// The chat's working directory, whose project roots are searched. Set
    /// by [`with_session`](Self::with_session); without it there are none.
    pub cwd: Option<PathBuf>,
    /// Quip's config directory, whose `skills` is a user root.
    pub quip_config: Option<PathBuf>,
    /// The compatible agent directory, whose `skills` is a user root.
    pub compat_agent: Option<PathBuf>,
    /// The root of the skills shipped with Quip, as [`materialize_builtin`]
    /// wrote it. Searched last, so any other skill with the same name wins.
    pub builtin: Option<PathBuf>,
    /// Search the project roots before every other root, so that a project
    /// skill replaces another skill of the same name, as for a folder that a
    /// trust decision trusts. Otherwise they are searched after the user,
    /// Codex, Claude and plugin roots, so that a project cannot replace a
    /// user's skill. Set by [`with_project_first`](Self::with_project_first).
    pub project_first: bool,
}

impl SkillPaths {
    pub fn from_home(home: impl Into<PathBuf>) -> Self {
        let home = home.into();
        Self {
            codex: home.join(".codex"),
            claude: home.join(".claude"),
            home,
            cwd: None,
            quip_config: None,
            compat_agent: None,
            builtin: None,
            project_first: false,
        }
    }

    /// The same paths for a chat in `cwd`, also searching the user roots in
    /// Quip's `config` directory and the compatible agent directory, and the
    /// chat's project roots. Each path must be absolute.
    pub fn with_session(
        mut self,
        cwd: impl Into<PathBuf>,
        config: impl Into<PathBuf>,
        compat_agent: Option<PathBuf>,
    ) -> Self {
        self.cwd = Some(cwd.into());
        self.quip_config = Some(config.into());
        self.compat_agent = compat_agent;
        self
    }

    /// The same paths, also searching the built-in skill root.
    pub fn with_builtin(mut self, root: impl Into<PathBuf>) -> Self {
        self.builtin = Some(root.into());
        self
    }

    /// The same paths, searching the project roots first when `first` is
    /// set, for a chat whose folder a trust decision trusts, and otherwise
    /// after the user, Codex, Claude and plugin roots.
    pub fn with_project_first(mut self, first: bool) -> Self {
        self.project_first = first;
        self
    }

    /// Select global sources from the session's captured environment, never the
    /// daemon's environment. Without HOME there are no implicit global sources;
    /// callers can still supply explicit `SkillPaths` directly to `discover`.
    pub fn from_environment_snapshot(
        environment: &[(std::ffi::OsString, std::ffi::OsString)],
    ) -> Result<Option<Self>, SkillError> {
        fn variable(
            environment: &[(std::ffi::OsString, std::ffi::OsString)],
            name: &str,
        ) -> Result<Option<PathBuf>, SkillError> {
            let mut values = environment.iter().filter(|(key, _)| key == name);
            let value = values.next().map(|(_, value)| PathBuf::from(value));
            if values.next().is_some() {
                return Err(SkillError::Configuration(
                    "duplicate skill path variable in environment snapshot",
                ));
            }
            if value.as_ref().is_some_and(|value| !value.is_absolute()) {
                return Err(SkillError::Configuration(
                    "captured skill path variables must be absolute",
                ));
            }
            Ok(value)
        }
        let Some(home) = variable(environment, "HOME")? else {
            return Ok(None);
        };
        let mut paths = Self::from_home(home);
        if let Some(codex) = variable(environment, "CODEX_HOME")? {
            paths.codex = codex;
        }
        if let Some(claude) = variable(environment, "CLAUDE_CONFIG_DIR")? {
            paths.claude = claude;
        }
        Ok(Some(paths))
    }
}

#[derive(Clone, Debug)]
pub struct DiscoveryLimits {
    pub max_depth: usize,
    pub max_directories: usize,
    pub max_entries: usize,
    pub max_path_bytes: usize,
    pub max_skills: usize,
    pub max_roots: usize,
    pub max_frontmatter_bytes: usize,
    /// Maximum JSON bytes for the complete descriptor array, including escaping.
    pub max_index_bytes: usize,
    pub max_skill_bytes: usize,
    pub max_config_bytes: usize,
    pub max_diagnostics: usize,
}

impl Default for DiscoveryLimits {
    fn default() -> Self {
        Self {
            max_depth: 6,
            max_directories: 1024,
            max_entries: 16_384,
            max_path_bytes: 8 * 1024 * 1024,
            max_skills: 512,
            max_roots: 128,
            max_frontmatter_bytes: 128 * 1024,
            max_index_bytes: 2 * 1024 * 1024,
            max_skill_bytes: 2 * 1024 * 1024,
            max_config_bytes: 1024 * 1024,
            max_diagnostics: 128,
        }
    }
}

impl DiscoveryLimits {
    fn validate(&self) -> Result<(), SkillError> {
        // Hard ceilings bound recursion and allocations even for a mistaken
        // caller configuration. Lower limits remain useful for tests and UI.
        if self.max_depth > 32
            || !(1..=65_536).contains(&self.max_directories)
            || !(1..=1_000_000).contains(&self.max_entries)
            || !(1..=64 * 1024 * 1024).contains(&self.max_path_bytes)
            || !(1..=4096).contains(&self.max_skills)
            || !(1..=1024).contains(&self.max_roots)
            || !(16..=1024 * 1024).contains(&self.max_frontmatter_bytes)
            || !(2..=16 * 1024 * 1024).contains(&self.max_index_bytes)
            || !(1..=16 * 1024 * 1024).contains(&self.max_skill_bytes)
            || !(1..=16 * 1024 * 1024).contains(&self.max_config_bytes)
            || self.max_diagnostics > 4096
        {
            return Err(SkillError::Configuration("invalid skill resource limits"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SkillSource {
    Additional,
    Codex,
    Claude,
    ClaudePlugin {
        plugin: String,
    },
    /// A user root outside the Codex and Claude trees. The prompt index shows
    /// only the kind, never the root's path.
    User {
        #[serde(skip)]
        root: PathBuf,
    },
    /// A project root of the chat's working directory. The prompt index
    /// shows only the kind, never the root's path.
    Project {
        #[serde(skip)]
        root: PathBuf,
    },
    /// Shipped with Quip. A skill of any other source with the same name
    /// shadows it without a diagnostic.
    Builtin,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkillDescriptor {
    pub name: String,
    pub description: String,
    /// Canonical SKILL.md path. Resolve relative references against its parent.
    #[serde(skip)]
    pub path: PathBuf,
    /// Location advertised in the index and attached to a loaded skill.
    #[serde(rename = "path")]
    source_path: PathBuf,
    pub source: SkillSource,
    pub disable_model_invocation: bool,
    #[serde(skip)]
    origin: PathBuf,
    #[serde(skip)]
    plugin_root: Option<PathBuf>,
    #[serde(skip)]
    fingerprint: Fingerprint,
    #[serde(skip)]
    header_digest: String,
}

impl SkillDescriptor {
    /// The SKILL.md path as discovery found it, before symlinks were resolved:
    /// the reference agent's `filePath`. A `/skill:` block names this path
    /// and its parent, while loading checks the canonical [`path`](Self::path).
    pub fn origin(&self) -> &std::path::Path {
        &self.origin
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkillDiagnostic {
    /// Location for display, labelled when discovery has captured roots.
    /// JSON uses lossy display for invalid UTF-8 paths. Diagnostics are
    /// never used to select or open a skill.
    #[serde(serialize_with = "serialize_diagnostic_path")]
    pub path: PathBuf,
    pub message: String,
    /// Set when an earlier source took the skill's name, so a listing can
    /// group the copies under one collision. `path` is the
    /// skipped copy as discovery found it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collision: Option<SkillCollision>,
}

/// The skill that kept a name another copy also used.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkillCollision {
    pub name: String,
    /// The `SKILL.md` of the skill that loaded, as discovery found it: its
    /// [`SkillDescriptor::origin`].
    #[serde(serialize_with = "serialize_diagnostic_path")]
    pub winner: PathBuf,
}

fn serialize_diagnostic_path<S: serde::Serializer>(
    path: &std::path::Path,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&path.to_string_lossy())
}

#[derive(Debug, Serialize)]
pub struct SkillCatalog {
    pub skills: Vec<SkillDescriptor>,
    pub diagnostics: Vec<SkillDiagnostic>,
    pub omitted_diagnostics: usize,
    #[serde(skip)]
    labels: crate::ResourceLabels,
    #[serde(skip)]
    paths: SkillPaths,
    #[serde(skip)]
    limits: DiscoveryLimits,
}

/// Who asks [`SkillCatalog::load`] for a skill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invocation {
    /// The user's `/skill:` command. It may load a skill marked
    /// `disable-model-invocation`, and reads a body that is not UTF-8 with
    /// U+FFFD in place of each invalid sequence.
    User,
    /// The model's `load_skill`, which needs a UTF-8 body.
    Model,
}

/// An immutable copy of the loaded source. The runtime journals this content or
/// its blob reference with `sha256` before including it in model context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedSkill {
    pub skill: SkillDescriptor,
    pub markdown: String,
    pub sha256: String,
}

#[derive(Debug, thiserror::Error)]
pub enum SkillError {
    #[error("skill discovery was cancelled")]
    Cancelled,
    #[error("{0}")]
    Configuration(&'static str),
    #[error("skill is not present in this catalog")]
    NotFound,
    #[error("skill requires explicit user invocation")]
    ModelInvocationDisabled,
    #[error("skill or its plugin registration changed; rediscover before loading")]
    Changed,
    #[error("{0}")]
    Invalid(&'static str),
    /// Frontmatter that is not valid YAML: the line of the skill file where
    /// the problem is, counted from 1, and the parser's reason in plain
    /// words, with the usual fix when there is one. The reason never quotes
    /// the frontmatter.
    #[error("invalid YAML frontmatter at line {line}: {reason}")]
    Frontmatter { line: usize, reason: &'static str },
    #[error("{0}")]
    Limit(&'static str),
    #[error("could not read the skill files: {}", io_words(.0))]
    Io(std::io::ErrorKind),
}

/// What went wrong with a file, in plain words, after a colon: `could not
/// list this folder: permission denied`.
pub(super) fn io_words(kind: &std::io::ErrorKind) -> std::borrow::Cow<'static, str> {
    use std::io::ErrorKind;
    match kind {
        ErrorKind::NotFound => "not found".into(),
        ErrorKind::PermissionDenied => "permission denied".into(),
        ErrorKind::NotADirectory => "part of the path is not a folder".into(),
        ErrorKind::IsADirectory => "it is a folder".into(),
        other => other.to_string().into(),
    }
}

pub(super) fn check_cancelled(
    cancellation: &std::sync::atomic::AtomicBool,
) -> Result<(), SkillError> {
    if cancellation.load(std::sync::atomic::Ordering::Relaxed) {
        Err(SkillError::Cancelled)
    } else {
        Ok(())
    }
}

impl From<std::io::Error> for SkillError {
    fn from(error: std::io::Error) -> Self {
        // Do not copy parser excerpts or arbitrary filesystem error strings into
        // diagnostics; they can contain instruction bodies or secret values.
        // Only the error's kind is kept, and it is reported in fixed words.
        Self::Io(error.kind())
    }
}

impl SkillCatalog {
    /// The location to show for a skill in a listing or user invocation.
    pub fn origin_label(&self, skill: &SkillDescriptor) -> PathBuf {
        self.labels.skill_label(skill.origin())
    }

    /// Only these entries should be advertised to the model for selection.
    pub fn model_index(&self) -> impl Iterator<Item = &SkillDescriptor> {
        self.skills
            .iter()
            .filter(|skill| !skill.disable_model_invocation)
    }

    /// The entry `load` would read, found without touching the filesystem.
    pub fn find(&self, name: &str, invocation: Invocation) -> Result<&SkillDescriptor, SkillError> {
        let skill = self
            .skills
            .iter()
            .find(|skill| skill.name == name)
            .ok_or(SkillError::NotFound)?;
        if invocation == Invocation::Model && skill.disable_model_invocation {
            return Err(SkillError::ModelInvocationDisabled);
        }
        Ok(skill)
    }

    pub fn load(&self, name: &str, invocation: Invocation) -> Result<LoadedSkill, SkillError> {
        let skill = self.find(name, invocation)?;
        if let SkillSource::ClaudePlugin { plugin } = &skill.source {
            let roots = plugins::plugin_roots(&self.paths, &self.limits)?;
            if !roots.iter().any(|root| {
                &root.plugin == plugin && Some(&root.path) == skill.plugin_root.as_ref()
            }) {
                return Err(SkillError::Changed);
            }
        }
        files::load(skill, &self.limits, invocation)
    }
}
