//! Inventory and offline import of the earlier install's chats and settings.

mod apply;
mod batch;
mod preferences;
mod source_fs;

pub(crate) use apply::prepare_legacy_file;
pub use apply::{
    ImportSessionRequest, SessionImportError, bind_imported_session, list_imported_branches,
    reconvert_imported_session, write_imported_jsonl,
};
pub use batch::{ChatImportSelection, ChatImportWriter, ReviewedChatBatch};
pub use preferences::{LegacyPreferences, SettingsImportError, SettingsImportReview};

use crate::RuntimePaths;
use quip_agent::context::{
    IssueKind, ProjectionError,
    legacy::{LegacyImportLimits, LegacySession},
};
use quip_models::catalog::MODEL_CATALOG;
use rustix::fs::FileType;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fs, io,
    os::{fd::OwnedFd, unix::ffi::OsStrExt},
    path::{Component, Path, PathBuf},
};

const MAX_SETTINGS_FILE: usize = 8 * 1024 * 1024;

// Names the earlier install wrote, and identities that journals keep. Inventory
// and import read them as they are. Quip shows a source identity with another
// prefix (`shown_source_identity`), and a path under the earlier install's
// directories by that directory's label (`LegacySource::shown_path`). The two
// directories and the override variables are public only for the unpublished
// harness's guard (`quip-bench`), and hidden from the documentation.
/// The earlier install's runtime directory, under the home directory.
#[doc(hidden)]
pub const RUNTIME_DIR: &str = ".local/share/qwen-pi";
/// The earlier install's configuration directory, under the home directory.
#[doc(hidden)]
pub const CONFIG_DIR: &str = ".qwen-pi";
/// The variable the earlier launcher read first for its runtime directory.
const RUNTIME_VAR: &str = "QWEN_PI_HOME";
/// The variables the earlier launcher read for its runtime directory, in order.
#[doc(hidden)]
pub const RUNTIME_VARS: [&str; 3] = [RUNTIME_VAR, "QWEN4_HARNESS_HOME", "HARNESS_RUNTIME_DIR"];
/// The variable the earlier launcher read for its configuration directory.
#[doc(hidden)]
pub const CONFIG_VAR: &str = "QWEN_PI_CONFIG_HOME";
/// The runtime directory's agent folder, which holds `sessions` and
/// `settings.json`.
pub const AGENT_DIR: &str = "pi";
/// How text a user sees names the runtime's [`AGENT_DIR`] folder, as in
/// `earlier install/settings.json`.
pub const AGENT_LABEL: &str = "earlier install";
/// How text a user sees names the earlier install's runtime directory, as in
/// `earlier install runtime/models/<directory>`.
pub const RUNTIME_LABEL: &str = "earlier install runtime";
/// How text a user sees names the earlier install's configuration directory,
/// as in `earlier install configuration/settings.toml`.
pub const CONFIG_LABEL: &str = "earlier install configuration";
/// The start of a reviewed session's source identity.
pub(crate) const SOURCE_PREFIX: &str = "qwen-pi:";
/// Hashed first into a reviewed session's source identity.
const SOURCE_DOMAIN: &[u8] = b"strapon:qwen-pi-source:v1\0";
/// The start of the source identity of a session file that a client sent.
pub(crate) const FILE_PREFIX: &str = "pi-file:";
/// The prefixes journals keep, each with the prefix Quip shows in its place.
const SHOWN_PREFIXES: [(&str, &str); 2] = [(SOURCE_PREFIX, "legacy:"), (FILE_PREFIX, "file:")];

/// A source identity as Quip shows it, with the stored prefix replaced.
/// Journals keep the stored identity, which [`stored_source_identity`]
/// gives back.
pub fn shown_source_identity(identity: &str) -> String {
    SHOWN_PREFIXES
        .iter()
        .find_map(|(stored, shown)| {
            identity
                .strip_prefix(stored)
                .map(|rest| format!("{shown}{rest}"))
        })
        .unwrap_or_else(|| identity.to_owned())
}

/// The stored source identity for one given as Quip shows it, or for one
/// already in its stored form.
pub fn stored_source_identity(identity: &str) -> String {
    SHOWN_PREFIXES
        .iter()
        .find_map(|(stored, shown)| {
            identity
                .strip_prefix(shown)
                .map(|rest| format!("{stored}{rest}"))
        })
        .unwrap_or_else(|| identity.to_owned())
}

/// The runtime's label in place of its path.
fn serialize_runtime<S: serde::Serializer>(_: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(RUNTIME_LABEL)
}

fn serialize_source_identity<S: serde::Serializer>(
    identity: &str,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&shown_source_identity(identity))
}

/// Location hints. Inventory follows a source root alias once, then opens
/// each session directory and file relative to that pinned root.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacySource {
    #[serde(
        serialize_with = "serialize_path",
        deserialize_with = "deserialize_path"
    )]
    pub runtime: PathBuf,
    #[serde(
        serialize_with = "serialize_path",
        deserialize_with = "deserialize_path"
    )]
    pub config: PathBuf,
}

#[derive(Clone, Copy, Debug)]
pub struct InventoryLimits {
    pub max_directory_entries: usize,
    pub max_total_bytes: usize,
    pub session: LegacyImportLimits,
}

impl Default for InventoryLimits {
    fn default() -> Self {
        Self {
            max_directory_entries: 32_768,
            max_total_bytes: 1024 * 1024 * 1024,
            session: LegacyImportLimits::default(),
        }
    }
}

/// What inventory found. Its JSON shows the runtime and each settings file
/// and model directory by label (see [`LegacySource::shown_path`]); session
/// paths are relative to the sessions folder, as `import-session` takes them.
#[derive(Clone, Debug, Serialize)]
pub struct ImportInventory {
    #[serde(serialize_with = "serialize_runtime")]
    pub runtime: PathBuf,
    /// Relative paths are rooted at `sessions` in the runtime's [`AGENT_DIR`].
    pub sessions: Vec<SessionSource>,
    pub rejected_sessions: Vec<RejectedSession>,
    /// Equal digests are aliases. A collision with distinct digests needs an
    /// explicit source choice before applying any of those revisions.
    pub conflicting_sessions: Vec<SourceConflict>,
    pub settings: Vec<SettingsSource>,
    /// These are candidate directories. Inventory does not qualify artifacts.
    pub models: Vec<ExistingModel>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SessionSource {
    #[serde(serialize_with = "serialize_path")]
    pub path: PathBuf,
    #[serde(serialize_with = "serialize_paths")]
    pub aliases: Vec<PathBuf>,
    #[serde(serialize_with = "serialize_source_identity")]
    pub source_identity: String,
    pub original_session_id: String,
    pub format_version: u32,
    pub sha256: String,
    pub bytes: usize,
    pub entries: usize,
    pub empty: bool,
    pub cwd_requires_override: bool,
    /// Parser findings. Conversion must still validate each projected branch.
    pub issue_counts: BTreeMap<IssueKind, usize>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SourceConflict {
    #[serde(serialize_with = "serialize_source_identity")]
    pub source_identity: String,
    #[serde(serialize_with = "serialize_paths")]
    pub paths: Vec<PathBuf>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RejectedSession {
    #[serde(serialize_with = "serialize_path")]
    pub path: PathBuf,
    pub problem: SourceProblem,
}

#[derive(Clone, Debug)]
pub struct SettingsSource {
    /// The file on disk. JSON shows [`SettingsSourceKind::shown_path`].
    pub path: PathBuf,
    pub kind: SettingsSourceKind,
    pub snapshot: Result<SourceDigest, SourceProblem>,
}

impl Serialize for SettingsSource {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Shown<'a> {
            path: String,
            kind: SettingsSourceKind,
            snapshot: &'a Result<SourceDigest, SourceProblem>,
        }
        Shown {
            path: self.kind.shown_path(),
            kind: self.kind,
            snapshot: &self.snapshot,
        }
        .serialize(serializer)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsSourceKind {
    /// The earlier launcher's `settings.toml`.
    Launcher,
    /// The earlier agent's `settings.json`, in the runtime's [`AGENT_DIR`].
    Agent,
}

impl SettingsSourceKind {
    /// The settings file of this kind.
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Launcher => "settings.toml",
            Self::Agent => "settings.json",
        }
    }

    /// The settings file of this kind as text a user sees names it:
    /// `earlier install configuration/settings.toml` or
    /// `earlier install/settings.json`.
    pub fn shown_path(self) -> String {
        let label = match self {
            Self::Launcher => CONFIG_LABEL,
            Self::Agent => AGENT_LABEL,
        };
        format!("{label}/{}", self.file_name())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SourceDigest {
    pub bytes: usize,
    pub sha256: String,
}

#[derive(Clone, Debug)]
pub struct ExistingModel {
    pub id: &'static str,
    /// The directory on disk, with links resolved. JSON shows
    /// [`ExistingModel::shown_directory`] as `directory`.
    pub canonical_directory: PathBuf,
}

impl ExistingModel {
    /// Where inventory found the model, as text a user sees names it:
    /// `earlier install runtime/models/<directory>`, with the catalog's
    /// directory name, before links are resolved.
    pub fn shown_directory(&self) -> String {
        let directory = MODEL_CATALOG
            .iter()
            .find(|entry| entry.id == self.id)
            .and_then(|entry| entry.mac_artifact.directory)
            .unwrap_or(self.id);
        format!("{RUNTIME_LABEL}/models/{directory}")
    }
}

impl Serialize for ExistingModel {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Shown {
            id: &'static str,
            directory: String,
        }
        Shown {
            id: self.id,
            directory: self.shown_directory(),
        }
        .serialize(serializer)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SourceProblem {
    #[error("source file changed or disappeared")]
    Changed,
    #[error("source file cannot be read")]
    Unreadable,
    #[error("source is not a regular file")]
    NotRegular,
    #[error("source file exceeds its byte limit")]
    ByteLimit,
    #[error("migration inventory exceeds its aggregate byte limit")]
    TotalByteLimit,
    #[error("source file is not UTF-8")]
    InvalidUtf8,
    #[error("source file is not a supported version 3 session")]
    InvalidSession { line: Option<usize> },
    #[error("source session ID is invalid")]
    InvalidIdentity,
}

/// A failed read of the earlier install. `path` is a session path relative to
/// the sessions folder, or a path in one of the earlier install's
/// directories, which [`LegacySource`] gives by label before returning it.
#[derive(Debug, thiserror::Error)]
pub enum InventoryError {
    #[error("could not access migration source {path:?}: {error}")]
    Io {
        path: PathBuf,
        #[source]
        error: io::Error,
    },
    #[error("invalid relative session path {0:?}")]
    InvalidSessionPath(PathBuf),
    #[error("could not capture migration source {path:?}: {problem}")]
    Source {
        path: PathBuf,
        #[source]
        problem: SourceProblem,
    },
}

impl LegacySource {
    /// Read the same location overrides as the earlier launcher. Explicit
    /// arguments take precedence over environment overrides.
    pub fn from_environment(runtime: Option<&Path>, config: Option<&Path>) -> io::Result<Self> {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let runtime = runtime.map(Path::to_owned).or_else(|| {
            RUNTIME_VARS
                .into_iter()
                .filter_map(env::var_os)
                .find(|value| !value.is_empty())
                .map(PathBuf::from)
        });
        let config = config.map(Path::to_owned).or_else(|| {
            env::var_os(CONFIG_VAR)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        });
        Ok(Self {
            runtime: resolve_hint(runtime, home.as_deref(), RUNTIME_DIR)?,
            config: resolve_hint(config, home.as_deref(), CONFIG_DIR)?,
        })
    }

    /// A path as text a user sees shows it: in the runtime's [`AGENT_DIR`]
    /// folder, the runtime or the configuration directory, given either as
    /// located or with links resolved, by that directory's label and the
    /// rest of the path, such as `earlier install/sessions`. Any other path,
    /// such as a session path relative to the sessions folder, is unchanged.
    pub fn shown_path(&self, path: &Path) -> String {
        let mut roots = Vec::new();
        for (directory, label) in [(&self.runtime, RUNTIME_LABEL), (&self.config, CONFIG_LABEL)] {
            for root in [directory.clone()]
                .into_iter()
                .chain(canonical_future(directory).ok())
            {
                if label == RUNTIME_LABEL {
                    roots.push((root.join(AGENT_DIR), AGENT_LABEL));
                }
                roots.push((root, label));
            }
        }
        // A directory inside another is named by its own label.
        roots.sort_by_key(|(root, _)| std::cmp::Reverse(root.components().count()));
        let roots: Vec<(&Path, &str)> = roots
            .iter()
            .map(|(root, label)| (root.as_path(), *label))
            .collect();
        quip_types::compat::labeled(path, &roots).unwrap_or_else(|| path.display().to_string())
    }

    /// `error` with its path shown by [`LegacySource::shown_path`].
    pub(crate) fn relabel(&self, error: InventoryError) -> InventoryError {
        match error {
            InventoryError::Io { path, error } => InventoryError::Io {
                path: self.shown_path(&path).into(),
                error,
            },
            InventoryError::Source { path, problem } => InventoryError::Source {
                path: self.shown_path(&path).into(),
                problem,
            },
            error => error,
        }
    }

    pub fn inventory(&self, limits: InventoryLimits) -> Result<ImportInventory, InventoryError> {
        self.read_inventory(limits)
            .map_err(|error| self.relabel(error))
    }

    fn read_inventory(&self, limits: InventoryLimits) -> Result<ImportInventory, InventoryError> {
        let runtime = access(&self.runtime, canonical_future(&self.runtime))?;
        let mut remaining_names = limits.max_directory_entries;
        let mut remaining_bytes = limits.max_total_bytes;
        let mut report = ImportInventory {
            runtime,
            sessions: Vec::new(),
            rejected_sessions: Vec::new(),
            conflicting_sessions: Vec::new(),
            settings: Vec::new(),
            models: Vec::new(),
        };
        if let Some(root) = optional_root(&report.runtime)?
            && let Some(agent) = optional_directory(&root, AGENT_DIR, &report.runtime)?
        {
            let legacy_path = report.runtime.join(AGENT_DIR);
            if let Some(sessions) = optional_directory(&agent, "sessions", &legacy_path)? {
                let sessions_path = legacy_path.join("sessions");
                for (name, kind) in access(
                    &sessions_path,
                    source_fs::names(&sessions, &mut remaining_names),
                )? {
                    match kind {
                        FileType::Directory => {
                            let directory_path = sessions_path.join(&name);
                            let directory = access(
                                &directory_path,
                                source_fs::open_directory(&sessions, &name),
                            )?;
                            for (file, kind) in access(
                                &directory_path,
                                source_fs::names(&directory, &mut remaining_names),
                            )? {
                                if session_filename(&file) {
                                    report_session(
                                        &mut report,
                                        &directory,
                                        Path::new(&name).join(file),
                                        kind,
                                        limits.session,
                                        &mut remaining_bytes,
                                    )?;
                                }
                            }
                        }
                        _ if session_filename(&name) => report_session(
                            &mut report,
                            &sessions,
                            PathBuf::from(name),
                            kind,
                            limits.session,
                            &mut remaining_bytes,
                        )?,
                        _ => {}
                    }
                }
            }
            if let Some(settings) = inventory_settings(
                &agent,
                &legacy_path,
                "settings.json",
                SettingsSourceKind::Agent,
                &mut remaining_bytes,
            )? {
                report.settings.push(settings);
            }
        }
        match fs::canonicalize(&self.config) {
            Ok(config) => {
                let directory = access(&config, source_fs::open_root(&config))?;
                if let Some(settings) = inventory_settings(
                    &directory,
                    &config,
                    "settings.toml",
                    SettingsSourceKind::Launcher,
                    &mut remaining_bytes,
                )? {
                    report.settings.push(settings);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return access(&self.config, Err(error)),
        }
        report.models = existing_models(&report.runtime)?;
        report
            .sessions
            .sort_unstable_by(|left, right| left.path.cmp(&right.path));
        report
            .rejected_sessions
            .sort_unstable_by(|left, right| left.path.cmp(&right.path));
        coalesce_sessions(&mut report);
        Ok(report)
    }

    /// Find the same model candidates as inventory without reading chat files.
    pub fn model_candidates(&self) -> Result<Vec<ExistingModel>, InventoryError> {
        match fs::canonicalize(&self.runtime) {
            Ok(root) => existing_models(&root),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => access(&self.runtime, Err(error)),
        }
        .map_err(|error| self.relabel(error))
    }

    fn capture_settings(&self, reviewed: &SettingsSource) -> Result<Vec<u8>, InventoryError> {
        self.read_settings(reviewed)
            .map_err(|error| self.relabel(error))
    }

    fn read_settings(&self, reviewed: &SettingsSource) -> Result<Vec<u8>, InventoryError> {
        let (parent, name, directory) = match reviewed.kind {
            SettingsSourceKind::Launcher => {
                let config = canonicalize(&self.config)?;
                let directory = access(&config, source_fs::open_root(&config))?;
                (config, "settings.toml", directory)
            }
            SettingsSourceKind::Agent => {
                let runtime = canonicalize(&self.runtime)?;
                let root = access(&runtime, source_fs::open_root(&runtime))?;
                let parent = runtime.join(AGENT_DIR);
                let directory = access(
                    &parent,
                    source_fs::open_directory(&root, OsStr::new(AGENT_DIR)),
                )?;
                (parent, "settings.json", directory)
            }
        };
        let expected = reviewed
            .snapshot
            .as_ref()
            .map_err(|&problem| InventoryError::Source {
                path: reviewed.path.clone(),
                problem,
            })?;
        if parent.join(name) != reviewed.path {
            return Err(changed_source(&reviewed.path));
        }
        let mut remaining = MAX_SETTINGS_FILE;
        let bytes = source_fs::snapshot(
            &directory,
            OsStr::new(name),
            MAX_SETTINGS_FILE,
            &mut remaining,
        )
        .map_err(|problem| InventoryError::Source {
            path: reviewed.path.clone(),
            problem,
        })?;
        if SourceDigest::of(&bytes) != *expected {
            return Err(changed_source(&reviewed.path));
        }
        Ok(bytes)
    }

    /// Re-open a reviewed source, pinning the root and directory descriptors.
    /// The returned parser contains the exact reviewed original bytes. A stale
    /// inventory entry cannot silently import a new revision.
    pub fn capture_session(
        &self,
        expected: &SessionSource,
        limits: LegacyImportLimits,
    ) -> Result<LegacySession, InventoryError> {
        let path = &expected.path;
        let (runtime, captured) = self.snapshot_session(path, limits)?;
        let digest = SourceDigest::of(&captured);
        if digest.bytes != expected.bytes || digest.sha256 != expected.sha256 {
            return Err(changed_source(path));
        }
        let capture =
            parse_capture(&runtime, path, &captured, digest, limits).map_err(|problem| {
                InventoryError::Source {
                    path: path.clone(),
                    problem,
                }
            })?;
        let actual = &capture.source;
        if actual.source_identity != expected.source_identity
            || actual.format_version != expected.format_version
        {
            return Err(changed_source(path));
        }
        Ok(capture.session)
    }

    fn snapshot_session(
        &self,
        path: &Path,
        limits: LegacyImportLimits,
    ) -> Result<(PathBuf, Vec<u8>), InventoryError> {
        self.read_session(path, limits)
            .map_err(|error| self.relabel(error))
    }

    fn read_session(
        &self,
        path: &Path,
        limits: LegacyImportLimits,
    ) -> Result<(PathBuf, Vec<u8>), InventoryError> {
        let (child, file) = session_path(path)
            .ok_or_else(|| InventoryError::InvalidSessionPath(path.to_owned()))?;
        let runtime = canonicalize(&self.runtime)?;
        let root = access(&runtime, source_fs::open_root(&runtime))?;
        let agent = access(
            &runtime.join(AGENT_DIR),
            source_fs::open_directory(&root, OsStr::new(AGENT_DIR)),
        )?;
        let sessions_path = runtime.join(AGENT_DIR).join("sessions");
        let mut directory = access(
            &sessions_path,
            source_fs::open_directory(&agent, OsStr::new("sessions")),
        )?;
        if let Some(child) = child {
            directory = access(
                &sessions_path.join(child),
                source_fs::open_directory(&directory, child),
            )?;
        }
        let mut remaining = limits.max_source_bytes;
        let captured =
            source_fs::snapshot(&directory, file, limits.max_source_bytes, &mut remaining)
                .map_err(|problem| InventoryError::Source {
                    path: path.to_owned(),
                    problem,
                })?;
        Ok((runtime, captured))
    }
}

fn changed_source(path: &Path) -> InventoryError {
    InventoryError::Source {
        path: path.to_owned(),
        problem: SourceProblem::Changed,
    }
}

fn access<T>(path: &Path, result: io::Result<T>) -> Result<T, InventoryError> {
    result.map_err(|error| InventoryError::Io {
        path: path.to_owned(),
        error,
    })
}

fn canonicalize(path: &Path) -> Result<PathBuf, InventoryError> {
    access(path, fs::canonicalize(path))
}

fn import_destination(
    paths: &RuntimePaths,
    source_runtime: &Path,
    source_config: &Path,
) -> io::Result<Option<RuntimePaths>> {
    let state = canonical_future(&paths.state)?;
    let config = canonical_future(&paths.config)?;
    let source_config = canonical_future(source_config)?;
    for destination in [&state, &config] {
        if [source_runtime, source_config.as_path()]
            .into_iter()
            .any(|source| destination.starts_with(source) || source.starts_with(destination))
        {
            return Ok(None);
        }
    }
    RuntimePaths::new(state, config).map(Some)
}

fn canonical_future(path: &Path) -> io::Result<PathBuf> {
    let mut missing = Vec::new();
    let mut ancestor = path;
    loop {
        match fs::canonicalize(ancestor) {
            Ok(mut canonical) => {
                canonical.extend(missing.into_iter().rev());
                return Ok(canonical);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(ancestor.file_name().ok_or(error)?);
                ancestor = ancestor.parent().expect("file name has a parent");
            }
            Err(error) => return Err(error),
        }
    }
}

fn resolve_hint(hint: Option<PathBuf>, home: Option<&Path>, default: &str) -> io::Result<PathBuf> {
    let require_home = || {
        home.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "source path needs an absolute HOME",
            )
        })
    };
    let mut path = match hint {
        None => require_home()?.join(default),
        Some(path) => {
            if let Ok(relative) = path.strip_prefix("~") {
                require_home()?.join(relative)
            } else {
                path
            }
        }
    };
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "migration source path is empty",
        ));
    }
    if path.is_relative() {
        path = env::current_dir()?.join(path);
    }
    Ok(path)
}

fn optional_directory(
    directory: &OwnedFd,
    name: &str,
    parent: &Path,
) -> Result<Option<OwnedFd>, InventoryError> {
    match source_fs::open_directory(directory, OsStr::new(name)) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => access(&parent.join(name), Err(error)),
    }
}

fn optional_root(path: &Path) -> Result<Option<OwnedFd>, InventoryError> {
    match source_fs::open_root(path) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => access(path, Err(error)),
    }
}

fn session_filename(name: &OsStr) -> bool {
    Path::new(name).extension() == Some(OsStr::new("jsonl"))
}

fn session_path(path: &Path) -> Option<(Option<&OsStr>, &OsStr)> {
    let mut parts = path.components();
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Component::Normal(file)), None, None) if session_filename(file) => Some((None, file)),
        (Some(Component::Normal(child)), Some(Component::Normal(file)), None)
            if session_filename(file) =>
        {
            Some((Some(child), file))
        }
        _ => None,
    }
}

fn report_session(
    report: &mut ImportInventory,
    directory: &OwnedFd,
    path: PathBuf,
    kind: FileType,
    limits: LegacyImportLimits,
    remaining: &mut usize,
) -> Result<(), InventoryError> {
    let captured = if kind != FileType::RegularFile {
        Err(SourceProblem::NotRegular)
    } else {
        source_fs::snapshot(
            directory,
            path.file_name().expect("directory entry has a name"),
            limits.max_source_bytes,
            remaining,
        )
        .and_then(|bytes| {
            parse_capture(
                &report.runtime,
                &path,
                &bytes,
                SourceDigest::of(&bytes),
                limits,
            )
        })
    };
    match captured {
        Ok(capture) => report.sessions.push(capture.source),
        Err(problem @ SourceProblem::TotalByteLimit) => {
            return Err(InventoryError::Source { path, problem });
        }
        Err(problem) => report
            .rejected_sessions
            .push(RejectedSession { path, problem }),
    }
    Ok(())
}

struct CapturedSession {
    source: SessionSource,
    session: LegacySession,
}

fn parse_capture(
    root: &Path,
    path: &Path,
    bytes: &[u8],
    digest: SourceDigest,
    limits: LegacyImportLimits,
) -> Result<CapturedSession, SourceProblem> {
    let input = std::str::from_utf8(bytes).map_err(|_| SourceProblem::InvalidUtf8)?;
    let session =
        LegacySession::parse_with_limits("unidentified", input, limits).map_err(|error| {
            // Parser failures can include source text. The inventory exposes only
            // the location and error category.
            let line = match error {
                ProjectionError::InvalidImport { line, .. } => Some(line),
                _ => None,
            };
            SourceProblem::InvalidSession { line }
        })?;
    let id = session.header()["id"]
        .as_str()
        .expect("the session parser requires a string ID");
    if id.len() > 256 || id.chars().any(char::is_control) {
        return Err(SourceProblem::InvalidIdentity);
    }
    let mut identity = Sha256::new();
    identity.update(SOURCE_DOMAIN);
    identity.update(root.as_os_str().as_bytes());
    identity.update(b"\0");
    identity.update(id.as_bytes());
    let source_identity = format!("{SOURCE_PREFIX}{}", digest_hex(&identity.finalize()));
    let mut issue_counts = BTreeMap::new();
    for issue in session.import_issues() {
        *issue_counts.entry(issue.kind).or_insert(0) += 1;
    }
    let cwd_requires_override = session.header()["cwd"]
        .as_str()
        .is_none_or(|cwd| !Path::new(cwd).is_absolute() || !Path::new(cwd).is_dir());
    Ok(CapturedSession {
        source: SessionSource {
            path: path.to_owned(),
            aliases: Vec::new(),
            source_identity: source_identity.clone(),
            original_session_id: id.into(),
            format_version: session.provenance().format_version,
            sha256: digest.sha256,
            bytes: digest.bytes,
            entries: session.entries().len(),
            empty: session.entries().is_empty(),
            cwd_requires_override,
            issue_counts,
        },
        session: session.with_source_identity(source_identity),
    })
}

fn coalesce_sessions(report: &mut ImportInventory) {
    let mut first_by_digest = BTreeMap::<(String, String), usize>::new();
    let mut accepted: Vec<SessionSource> = Vec::new();
    for session in report.sessions.drain(..) {
        let key = (session.source_identity.clone(), session.sha256.clone());
        if let Some(&first) = first_by_digest.get(&key) {
            accepted[first].aliases.push(session.path);
        } else {
            first_by_digest.insert(key, accepted.len());
            accepted.push(session);
        }
    }
    let mut by_identity = BTreeMap::<String, Vec<PathBuf>>::new();
    for session in &accepted {
        by_identity
            .entry(session.source_identity.clone())
            .or_default()
            .push(session.path.clone());
    }
    report.conflicting_sessions = by_identity
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .map(|(source_identity, paths)| SourceConflict {
            source_identity,
            paths,
        })
        .collect();
    report.sessions = accepted;
}

fn inventory_settings(
    directory: &OwnedFd,
    parent: &Path,
    name: &str,
    kind: SettingsSourceKind,
    remaining_bytes: &mut usize,
) -> Result<Option<SettingsSource>, InventoryError> {
    let path = parent.join(name);
    let Some(file_kind) = access(&path, source_fs::file_kind(directory, OsStr::new(name)))? else {
        return Ok(None);
    };
    let snapshot = if file_kind == FileType::RegularFile {
        source_fs::snapshot(
            directory,
            OsStr::new(name),
            MAX_SETTINGS_FILE,
            remaining_bytes,
        )
        .map(|bytes| SourceDigest::of(&bytes))
    } else {
        Err(SourceProblem::NotRegular)
    };
    if matches!(snapshot, Err(SourceProblem::TotalByteLimit)) {
        return Err(InventoryError::Source {
            path,
            problem: SourceProblem::TotalByteLimit,
        });
    }
    Ok(Some(SettingsSource {
        path,
        kind,
        snapshot,
    }))
}

impl SourceDigest {
    fn of(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.len(),
            sha256: digest_hex(&Sha256::digest(bytes)),
        }
    }
}

fn digest_hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// JSON strings for ordinary paths, with a lossless byte representation for
/// paths that cannot be represented as UTF-8.
#[derive(Serialize)]
#[serde(untagged)]
enum ReportPath<'a> {
    Text(&'a str),
    Bytes { unix_path_hex: String },
}

impl<'a> From<&'a Path> for ReportPath<'a> {
    fn from(path: &'a Path) -> Self {
        match path.to_str() {
            Some(path) => Self::Text(path),
            None => Self::Bytes {
                unix_path_hex: digest_hex(path.as_os_str().as_bytes()),
            },
        }
    }
}

pub(crate) fn serialize_path<S: serde::Serializer>(
    path: &Path,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    ReportPath::from(path).serialize(serializer)
}

fn deserialize_path<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<PathBuf, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged, deny_unknown_fields)]
    enum EncodedPath {
        Text(PathBuf),
        Bytes { unix_path_hex: String },
    }

    match EncodedPath::deserialize(deserializer)? {
        EncodedPath::Text(path) => Ok(path),
        EncodedPath::Bytes { unix_path_hex } => {
            use std::{ffi::OsString, os::unix::ffi::OsStringExt};
            let invalid = || serde::de::Error::custom("invalid hexadecimal path");
            let (hex, remainder) = unix_path_hex.as_bytes().as_chunks::<2>();
            if !remainder.is_empty() {
                return Err(invalid());
            }
            let bytes: Vec<u8> = hex
                .iter()
                .map(|pair| {
                    let digit = |byte: u8| char::from(byte).to_digit(16).ok_or_else(invalid);
                    Ok((digit(pair[0])? * 16 + digit(pair[1])?) as u8)
                })
                .collect::<Result<_, D::Error>>()?;
            Ok(OsString::from_vec(bytes).into())
        }
    }
}

fn serialize_paths<S: serde::Serializer>(
    paths: &[PathBuf],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(paths.iter().map(|path| ReportPath::from(path.as_path())))
}

fn existing_models(root: &Path) -> Result<Vec<ExistingModel>, InventoryError> {
    let mut models = Vec::new();
    for entry in &MODEL_CATALOG {
        let Some(directory) = entry.mac_artifact.directory else {
            continue;
        };
        let path = root.join("models").join(directory);
        match fs::canonicalize(&path) {
            Ok(canonical_directory) if canonical_directory.is_dir() => {
                models.push(ExistingModel {
                    id: entry.id,
                    canonical_directory,
                });
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return access(&path, Err(error)),
        }
    }
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source identity shows with another prefix, and either form gives
    /// back the stored identity journals keep; any other text stays.
    #[test]
    fn source_identities_show_another_prefix_and_take_either_form() {
        let digest = "ab".repeat(32);
        for (stored, shown) in [
            (
                format!("{SOURCE_PREFIX}{digest}"),
                format!("legacy:{digest}"),
            ),
            (format!("{FILE_PREFIX}{digest}"), format!("file:{digest}")),
        ] {
            assert_eq!(shown_source_identity(&stored), shown);
            assert_eq!(stored_source_identity(&shown), stored);
            assert_eq!(stored_source_identity(&stored), stored);
        }
        assert_eq!(shown_source_identity("other:1"), "other:1");
        assert_eq!(stored_source_identity("other:1"), "other:1");
    }

    #[test]
    fn migration_record_paths_round_trip_non_utf8_and_reject_malformed_hex() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let source = LegacySource {
            runtime: OsString::from_vec(b"/old-\xff".to_vec()).into(),
            config: "/old-config".into(),
        };
        let record = serde_json::to_value(&source).unwrap();
        assert_eq!(record["runtime"]["unix_path_hex"], "2f6f6c642dff");
        assert_eq!(record["config"], "/old-config");
        let decoded: LegacySource = serde_json::from_value(record).unwrap();
        assert_eq!(decoded.runtime, source.runtime);
        assert_eq!(decoded.config, source.config);
        for malformed in ["2f6", "é"] {
            let encoded =
                serde_json::json!({"runtime":{"unix_path_hex":malformed},"config":"/settings"});
            assert!(serde_json::from_value::<LegacySource>(encoded).is_err());
        }
    }

    #[test]
    fn settings_lookup_uses_the_same_pinned_directory_as_the_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        fs::create_dir(&config).unwrap();
        fs::write(config.join("settings.toml"), "original").unwrap();
        let pinned = source_fs::open_root(&config).unwrap();
        fs::rename(&config, root.path().join("moved")).unwrap();
        fs::create_dir(&config).unwrap();

        let mut limit = 32;
        let found = inventory_settings(
            &pinned,
            &config,
            "settings.toml",
            SettingsSourceKind::Launcher,
            &mut limit,
        )
        .unwrap()
        .unwrap()
        .snapshot
        .unwrap();
        assert_eq!(found.sha256, SourceDigest::of(b"original").sha256);
    }
}
