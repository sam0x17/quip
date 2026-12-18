//! Discovery of the executable resources a chat's folder defines.
//!
//! A scan reads fixed paths below the discovery root, never recursing:
//! `.quip/mcp.json`, then the legacy project directory's `mcp.json`, then the
//! executables directly in `.quip/extensions/`. It resolves each valid
//! definition to the files its launch would open, with the chat's captured environment
//! and never the daemon's, and records their identities. It starts nothing
//! and writes nothing.

use super::{
    FileRef, IdentityCache, NotUtf8, ResourceKind, display_name, display_text,
    identity::{self, Definition, EntryParts},
    mcp_config::{self, Stdio},
};
use crate::mcp::view::redact_url;
use quip_tools::{
    extension::validate_extension_name,
    native::{
        launch_check::{LaunchCheckError, LaunchFile},
        mcp::{McpEndpoint, McpSession, set_identity_environment},
    },
};
use quip_types::compat;
use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fmt,
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

/// Most valid entries a manifest holds. A folder with more can never be
/// approved.
pub(super) const MAX_MANIFEST_ENTRIES: usize = 64;
/// Largest executable hashed; node and similar runtimes exceed 128 MiB.
pub(super) const MAX_EXECUTABLE_BYTES: u64 = 256 * 1024 * 1024;
/// Most project files one entry's arguments may name.
pub(super) const MAX_REFERENCED_FILES: usize = 8;
/// Largest project file an argument may name.
pub(super) const MAX_REFERENCED_BYTES: u64 = 64 * 1024 * 1024;
/// Most extensions a folder may define.
pub(super) const MAX_EXTENSIONS: usize = 32;
/// Most entries read from `.quip/extensions/`.
const MAX_DIRECTORY_ENTRIES: usize = 4096;
/// Levels the search for a project base climbs, the discovery root included.
const MAX_BASE_LEVELS: usize = 64;
const MAX_DIAGNOSTICS: usize = 64;
const MAX_DIAGNOSTIC_BYTES: usize = 512;
const MAX_REASON_BYTES: usize = 512;
const MAX_SUMMARY_BYTES: usize = 128;

/// Names in the legacy project directory, whose files another tool writes:
/// its MCP servers, which a scan reads, and its settings and extensions,
/// which it only notes.
pub(super) const COMPAT_MCP: &str = "mcp.json";
pub(super) const COMPAT_SETTINGS: &str = "settings.json";
pub(super) const COMPAT_EXTENSIONS: &str = "extensions";
const QUIP_MCP: &str = ".quip/mcp.json";
const EXTENSIONS: &str = ".quip/extensions";
const EXTENSION_NAME_REASON: &str = "extension file names use 1 to 32 lowercase letters, digits, or hyphens and start with a letter or digit";

/// A file a scan reads or notes: where it is below the discovery root, and
/// how its entries' `source` and its diagnostics name it. A file in the
/// legacy project directory is named by that directory's label, such as
/// `legacy project directory/mcp.json`.
struct ProjectFile {
    path: PathBuf,
    shown: String,
}

impl ProjectFile {
    fn quip(path: &str) -> Self {
        Self {
            path: PathBuf::from(path),
            shown: path.to_owned(),
        }
    }

    fn compat(name: &str) -> Self {
        Self {
            path: Path::new(compat::PROJECT_DIR).join(name),
            shown: compat::project_file(name),
        }
    }
}

/// A file in the legacy project directory, below the discovery root.
#[cfg(test)]
pub(super) fn compat_path(name: &str) -> PathBuf {
    ProjectFile::compat(name).path
}

/// How a scan names a file in the legacy project directory.
#[cfg(test)]
pub(super) fn compat_shown(name: &str) -> String {
    ProjectFile::compat(name).shown
}

/// What a scan reads besides the files.
pub struct ScanInput<'a> {
    /// The chat's working directory, absolute.
    pub cwd: &'a Path,
    /// The chat's captured environment. `PATH` finds bare commands, `HOME`
    /// expands `~`, and `env` templates read from it.
    pub environment: &'a [(OsString, OsString)],
    /// Quip's configuration directory. A folder whose `.quip` is that
    /// directory, such as the home directory, has no `.quip` resources:
    /// neither `.quip/mcp.json` nor `.quip/extensions/`.
    pub config_dir: &'a Path,
}

/// The executable resources of one discovery root.
#[derive(Clone, Debug)]
pub struct ProjectScan {
    /// The canonical working directory, with its on-disk case on macOS.
    pub discovery_root: PathBuf,
    /// The nearest folder at or above the discovery root that holds a `.git`
    /// entry, or the discovery root.
    pub project_base: PathBuf,
    /// Valid and invalid entries, sorted by id.
    pub entries: Vec<ProjectEntry>,
    /// Whether more than 64 entries are valid. The manifest then holds the
    /// first 64 by id and can never be approved.
    pub truncated: bool,
    /// `sha256:` and the SHA-256 of the manifest's canonical JSON.
    pub manifest_digest: String,
    /// Problems with the folder's files that belong to no entry, at most 64,
    /// each starting with the file it concerns.
    pub diagnostics: Vec<String>,
}

impl ProjectScan {
    /// The manifest: `(id, entry_digest)` of each valid entry in id order,
    /// at most 64.
    pub fn manifest(&self) -> impl Iterator<Item = (&str, &str)> {
        manifest(&self.entries)
    }

    pub fn entry(&self, id: &str) -> Option<&ProjectEntry> {
        self.entries
            .binary_search_by(|entry| entry.id.as_str().cmp(id))
            .ok()
            .map(|index| &self.entries[index])
    }
}

fn manifest(entries: &[ProjectEntry]) -> impl Iterator<Item = (&str, &str)> {
    entries
        .iter()
        .filter_map(|entry| Some((entry.id.as_str(), entry.resolved()?.entry_digest.as_str())))
        .take(MAX_MANIFEST_ENTRIES)
}

/// One project executable resource. Every text field is display-safe: an
/// invalid entry whose name holds a control character or another character
/// that `{:?}` escapes shows it escaped as `{:?}` does, without the quotes,
/// in `id`, `name` and `source`.
#[derive(Clone, Debug)]
pub struct ProjectEntry {
    /// `mcp/<name>` or `extension/<name>`.
    pub id: String,
    pub kind: ResourceKind,
    /// The server's key in its file or the extension's file name.
    pub name: String,
    /// The file relative to the discovery root, or a public launch label.
    pub source: String,
    /// The definition in one display-safe line of at most 128 bytes, such
    /// as `./server.sh --stdio`, `https://host/mcp` or
    /// `.quip/extensions/lint`. A URL loses its userinfo and each query
    /// value becomes `…`, as in the `/mcp` manager.
    pub summary: String,
    pub state: EntryState,
}

impl ProjectEntry {
    pub fn resolved(&self) -> Option<&ResolvedEntry> {
        match &self.state {
            EntryState::Valid(resolved) => Some(resolved),
            EntryState::Invalid { .. } => None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum EntryState {
    Valid(Box<ResolvedEntry>),
    /// The entry can never start; `reason` is display-safe.
    Invalid {
        reason: String,
    },
}

/// A valid entry: what a decision binds to and how to start it.
#[derive(Clone, Debug)]
pub struct ResolvedEntry {
    /// Digest of the definition as written.
    pub definition_digest: String,
    /// The executable, for entries that start a process.
    pub executable: Option<FileRef>,
    /// Digest of `executable`'s record, for entries that start a process.
    pub executable_digest: Option<String>,
    /// Project files the arguments name, in argument order.
    pub referenced: Vec<FileRef>,
    /// Digest of `referenced`.
    pub referenced_digest: String,
    /// Digest of the kind, id, source, definition digest and file records.
    pub entry_digest: String,
    /// The command as written, for a stdio server whose command is a bare
    /// name that the captured `PATH` resolved. Another `PATH` can resolve it
    /// to another file, which changes the entry.
    pub bare_command: Option<String>,
    pub launch: ProjectLaunch,
}

/// How to start an admitted entry.
#[derive(Clone)]
pub enum ProjectLaunch {
    /// The endpoint to open. A stdio endpoint carries its executable and
    /// referenced files to verify before each spawn; an HTTP endpoint has no
    /// credentials.
    Mcp(McpEndpoint),
    /// An extension executable, started with no arguments in the chat's
    /// working directory and environment, and verified before each start.
    Extension(LaunchFile),
}

impl fmt::Debug for ProjectLaunch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mcp(McpEndpoint::Stdio {
                executable,
                args,
                cwd,
                verify,
                ..
            }) => formatter
                .debug_struct("McpStdio")
                .field("executable", executable)
                .field("args", args)
                .field("cwd", cwd)
                .field("environment", &"[redacted]")
                .field("verify", verify)
                .finish(),
            Self::Mcp(McpEndpoint::Http { url, .. }) => formatter
                .debug_struct("McpHttp")
                .field("url", url)
                .finish_non_exhaustive(),
            Self::Extension(executable) => formatter
                .debug_tuple("Extension")
                .field(executable)
                .finish(),
        }
    }
}

/// A working directory that cannot be scanned.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ScanError {
    #[error("the working directory must be an absolute path")]
    Relative,
    #[error("cannot open the working directory: {0}")]
    Unreadable(io::ErrorKind),
    #[error("the working directory's path is not valid UTF-8")]
    NotUtf8,
}

/// The canonical form of a chat's working directory, which keys its
/// decisions. On macOS it has the on-disk case of each component, so one
/// folder has one key on a case-insensitive volume.
pub fn discovery_root(cwd: &Path) -> Result<PathBuf, ScanError> {
    if !cwd.is_absolute() {
        return Err(ScanError::Relative);
    }
    let root = canonical_directory(cwd).map_err(|error| ScanError::Unreadable(error.kind()))?;
    if root.to_str().is_none() {
        return Err(ScanError::NotUtf8);
    }
    Ok(root)
}

#[cfg(target_vendor = "apple")]
fn canonical_directory(path: &Path) -> io::Result<PathBuf> {
    use rustix::fs::{Mode, OFlags};
    use std::os::unix::ffi::OsStringExt;
    let directory = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let path = rustix::fs::getpath(&directory)?;
    Ok(PathBuf::from(OsString::from_vec(path.into_bytes())))
}

#[cfg(not(target_vendor = "apple"))]
fn canonical_directory(path: &Path) -> io::Result<PathBuf> {
    let path = fs::canonicalize(path)?;
    if !fs::metadata(&path)?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok(path)
}

/// The nearest folder at or above `root`, at most 64 levels up, that holds a
/// `.git` directory or file, without running Git; `root` when there is none.
/// A worktree checkout has its own `.git` file, so paths relative to the
/// project base match between a project and its worktrees.
pub fn project_base(root: &Path) -> PathBuf {
    root.ancestors()
        .take(MAX_BASE_LEVELS)
        .find(|directory| {
            fs::metadata(directory.join(".git"))
                .is_ok_and(|metadata| metadata.is_dir() || metadata.is_file())
        })
        .unwrap_or(root)
        .to_path_buf()
}

/// Check for a project definition before background registration. Use only
/// the two bounded manifests. A dormant chat must not resolve executables,
/// read extensions or load its captured environment just to do this check.
pub(crate) fn global_mcp_unshadowed(cwd: &Path, config: &Path, name: &str) -> bool {
    use rustix::fs::{Mode, OFlags, open, openat};
    use rustix::io::Errno;

    // A background scan must not open the working directory on macOS
    // or follow a project link into unrelated folders.
    if !cwd.is_absolute() || !fs::symlink_metadata(cwd).is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    for folder in [".quip", compat::PROJECT_DIR] {
        let dir = cwd.join(folder);
        match fs::symlink_metadata(&dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Ok(meta) if meta.is_dir() => {}
            _ => return false,
        }
        if folder == ".quip" && same_file(&dir, config) {
            continue;
        }
        let Ok(parent) = open(&dir, flags | OFlags::DIRECTORY, Mode::empty()) else {
            return false;
        };
        let file = match openat(
            &parent,
            "mcp.json",
            flags | OFlags::NONBLOCK | OFlags::NOCTTY,
            Mode::empty(),
        ) {
            Ok(file) => fs::File::from(file),
            Err(Errno::NOENT) => continue,
            Err(_) => return false,
        };
        let Ok(parsed) = read_regular(file, mcp_config::MAX_FILE_BYTES)
            .and_then(|bytes| mcp_config::parse(&bytes))
        else {
            return false;
        };
        if parsed.servers.iter().any(|server| server.name == name) {
            return false;
        }
    }
    true
}

fn mcp_files(quip: bool) -> impl Iterator<Item = ProjectFile> {
    quip.then(|| ProjectFile::quip(QUIP_MCP))
        .into_iter()
        .chain([ProjectFile::compat(COMPAT_MCP)])
}

fn read_mcp(path: &Path) -> Result<Option<mcp_config::Parsed>, String> {
    read_bounded(path, mcp_config::MAX_FILE_BYTES)?
        .map(|bytes| mcp_config::parse(&bytes))
        .transpose()
}

/// Scans the folder `input.cwd` for project MCP servers and extensions.
/// Files that are
/// missing, unreadable or malformed give diagnostics or invalid entries,
/// never an error; only a working directory that cannot be opened is one.
/// Executables and referenced files are hashed unless `cache` holds them.
pub fn scan_directory(
    input: &ScanInput<'_>,
    cache: &IdentityCache,
) -> Result<ProjectScan, ScanError> {
    scan_selected(input, cache, &Default::default(), ScanMode::Review)
}

pub(super) enum ScanMode {
    /// Review or use the selection, including explicit executables.
    Review,
    /// Only the MCP manager uses this scan. Skip unrelated executables
    /// when neither manifest defines a server.
    McpView,
    /// Only automatic definitions visible when the chat was created can
    /// receive approval from a trusted parent folder.
    Baseline,
}

/// Use the normal project trust boundary for explicit native executables.
/// A CLI path adds a candidate to review, never a grant. The path and file
/// identity are checked again by the launch host before starting it.
pub(super) fn scan_selected(
    input: &ScanInput<'_>,
    cache: &IdentityCache,
    launch: &quip_types::LaunchExtensions,
    mode: ScanMode,
) -> Result<ProjectScan, ScanError> {
    let discovery_root = discovery_root(input.cwd)?;
    let project_base = project_base(&discovery_root);
    let mut scanner = Scanner {
        root: &discovery_root,
        base: &project_base,
        environment: input.environment,
        cache,
        entries: Vec::new(),
        diagnostics: Vec::new(),
    };
    let quip = !same_file(&discovery_root.join(".quip"), input.config_dir);
    scanner.mcp(quip);
    // If there are servers, include extensions as usual. Their entries
    // count towards the same manifest limit that governs admission.
    let include_extensions = !matches!(mode, ScanMode::McpView) || !scanner.entries.is_empty();
    if include_extensions && quip && !launch.no_extensions {
        scanner.extensions(launch);
    }
    if include_extensions && !matches!(mode, ScanMode::Baseline) {
        let mut explicit = BTreeSet::new();
        for path in &launch.paths {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if explicit.insert(name) {
                let entry = scanner.extension_entry(path, name.to_owned());
                scanner.entries.push(entry);
            }
        }
    }
    if !matches!(mode, ScanMode::McpView) {
        scanner.compat_notes();
    }
    let Scanner {
        mut entries,
        diagnostics,
        ..
    } = scanner;
    entries.sort_by(|a, b| a.id.cmp(&b.id));
    let valid = entries
        .iter()
        .filter(|entry| entry.resolved().is_some())
        .count();
    Ok(ProjectScan {
        manifest_digest: identity::manifest_digest(manifest(&entries)),
        truncated: valid > MAX_MANIFEST_ENTRIES,
        discovery_root,
        project_base,
        entries,
        diagnostics,
    })
}

struct Scanner<'a> {
    root: &'a Path,
    base: &'a Path,
    environment: &'a [(OsString, OsString)],
    cache: &'a IdentityCache,
    entries: Vec<ProjectEntry>,
    diagnostics: Vec<String>,
}

impl Scanner<'_> {
    fn diagnose(&mut self, source: &str, message: impl fmt::Display) {
        if self.diagnostics.len() < MAX_DIAGNOSTICS {
            self.diagnostics.push(display_text(
                &format!("{source}: {message}"),
                MAX_DIAGNOSTIC_BYTES,
            ));
        }
    }

    /// A variable of the captured environment, if it is set and not empty.
    fn variable(&self, name: &str) -> Option<&OsStr> {
        self.environment
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_os_str())
            .filter(|value| !value.is_empty())
    }

    /// Servers of `.quip/mcp.json`, unless `.quip` is Quip's own
    /// configuration directory, then of the legacy project directory's
    /// `mcp.json`. A `.quip` server hides a legacy server of the same name.
    fn mcp(&mut self, quip: bool) {
        let mut names = BTreeSet::new();
        for file in mcp_files(quip) {
            let source = file.shown.as_str();
            let parsed = match read_mcp(&self.root.join(&file.path)) {
                Ok(Some(parsed)) => parsed,
                Ok(None) => continue,
                Err(message) => {
                    self.diagnose(source, message);
                    continue;
                }
            };
            for note in parsed.notes {
                self.diagnose(source, note);
            }
            for server in parsed.servers {
                if !names.insert(server.name.clone()) {
                    self.diagnose(
                        source,
                        format_args!("server {:?} is hidden by .quip/mcp.json", server.name),
                    );
                    continue;
                }
                if let Some(entry) = self.mcp_entry(source, server) {
                    self.entries.push(entry);
                }
            }
        }
    }

    fn mcp_entry(&self, source: &str, server: mcp_config::Server) -> Option<ProjectEntry> {
        // A valid name is shown as it is written; see `display_name`.
        let name = server.name;
        let id = format!("mcp/{}", display_name(&name));
        let (kind, summary, state) = match server.definition {
            mcp_config::Definition::Disabled => return None,
            mcp_config::Definition::Invalid { kind, reason } => (kind, String::new(), Err(reason)),
            mcp_config::Definition::Stdio(stdio) => (
                ResourceKind::McpStdio,
                command_line(&stdio.command, &stdio.args),
                self.stdio(&id, &name, source, &stdio),
            ),
            mcp_config::Definition::Http { url } => {
                let state = self.http(&id, &name, source, &url);
                // As the `/mcp` manager shows a URL: a project file can hold
                // a key in it, and the summary is displayed and saved.
                (ResourceKind::McpHttp, redact_url(&url), state)
            }
        };
        Some(ProjectEntry {
            id,
            kind,
            name: display_name(&name),
            source: source.to_owned(),
            summary: display_text(&summary, MAX_SUMMARY_BYTES),
            state: match state {
                Ok(resolved) => EntryState::Valid(Box::new(resolved)),
                Err(reason) => EntryState::Invalid {
                    reason: display_text(&reason, MAX_REASON_BYTES),
                },
            },
        })
    }

    fn stdio(
        &self,
        id: &str,
        name: &str,
        source: &str,
        stdio: &Stdio,
    ) -> Result<ResolvedEntry, String> {
        let home = self.variable("HOME").map(Path::new);
        let tilde = |value: &str| {
            mcp_config::expand_home(value, home)
                .ok_or_else(|| "captured environment has no HOME".to_owned())
        };
        // Relative to the discovery root, with `.` and `..` resolved as
        // `path.resolve` resolves them.
        let cwd = match &stdio.cwd {
            None => self.root.to_path_buf(),
            Some(cwd) => lexical(&self.root.join(tilde(cwd)?)),
        };
        if !fs::metadata(&cwd).is_ok_and(|metadata| metadata.is_dir()) {
            let project = self.root.join(compat::PROJECT_DIR);
            let shown = compat::labeled(&cwd, &[(&project, compat::PROJECT_DIR_LABEL)])
                .unwrap_or_else(|| cwd.display().to_string());
            return Err(format!("working directory {shown} is not a directory"));
        }
        let command = PathBuf::from(tilde(&stdio.command)?);
        let bare = !command.as_os_str().as_encoded_bytes().contains(&b'/');
        let executable = if !bare {
            let executable = normal(&cwd.join(&command));
            if !executable_file(&executable) {
                return Err(format!(
                    "command {} is not an executable file",
                    stdio.command
                ));
            }
            executable
        } else {
            self.search_path(&stdio.command)?
        };
        let executable = self
            .cache
            .file(&executable, MAX_EXECUTABLE_BYTES)
            .map_err(|error| error.to_string())?;
        let args = stdio
            .args
            .iter()
            .map(|arg| tilde(arg))
            .collect::<Result<Vec<_>, _>>()?;
        let referenced = self.referenced(&cwd, &args)?;
        let mut overrides = Vec::with_capacity(stdio.env.len());
        for (key, value) in &stdio.env {
            let value =
                mcp_config::expand(value, |name| self.variable(name)).map_err(|missing| {
                    format!("environment variable {missing} is not set in this chat's environment")
                })?;
            overrides.push((OsString::from(key), value));
        }
        let mut environment: Vec<_> = self
            .environment
            .iter()
            .filter(|(key, _)| key != "PWD" && !stdio.env.keys().any(|name| key == name.as_str()))
            .cloned()
            .collect();
        environment.extend(overrides);
        // A project's `env` can neither forge nor drop the chat's identity,
        // and a project server serves its root chat only.
        set_identity_environment(&mut environment, self.environment, false);
        environment.push((OsString::from("PWD"), cwd.clone().into_os_string()));
        let endpoint = McpEndpoint::Stdio {
            executable: executable.path.clone(),
            args,
            cwd,
            environment,
            verify: std::iter::once(executable.clone())
                .chain(referenced.iter().cloned())
                .collect(),
        };
        McpSession::new(name.to_owned(), endpoint.clone()).map_err(|error| error.to_string())?;
        let executable = FileRef::new(&executable, self.base).map_err(|error| error.to_string())?;
        let referenced = referenced
            .iter()
            .map(|file| FileRef::new(file, self.base))
            .collect::<Result<Vec<_>, NotUtf8>>()
            .map_err(|error| error.to_string())?;
        let mut entry = resolved(
            id,
            Definition {
                kind: ResourceKind::McpStdio,
                name,
                source,
                command: Some(&stdio.command),
                args: &stdio.args,
                cwd: stdio.cwd.as_deref(),
                env: &stdio.env,
                url: None,
            },
            Some(executable),
            referenced,
            ProjectLaunch::Mcp(endpoint),
        );
        entry.bare_command = bare.then(|| stdio.command.clone());
        Ok(entry)
    }

    fn http(&self, id: &str, name: &str, source: &str, url: &str) -> Result<ResolvedEntry, String> {
        let endpoint = McpEndpoint::Http {
            url: url.to_owned(),
            bearer_token: None,
        };
        McpSession::new(name.to_owned(), endpoint.clone()).map_err(|error| error.to_string())?;
        Ok(resolved(
            id,
            Definition {
                kind: ResourceKind::McpHttp,
                name,
                source,
                command: None,
                args: &[],
                cwd: None,
                env: &Default::default(),
                url: Some(url),
            },
            None,
            Vec::new(),
            ProjectLaunch::Mcp(endpoint),
        ))
    }

    /// The first `dir/command` in the captured `PATH` that is an executable
    /// regular file, searched in [`absolute_entries`] only.
    fn search_path(&self, command: &str) -> Result<PathBuf, String> {
        let path = self
            .variable("PATH")
            .ok_or("captured environment has no PATH")?;
        absolute_entries(path)
            .map(|directory| directory.join(command))
            .find(|candidate| executable_file(candidate))
            .ok_or_else(|| format!("command {command} was not found in this chat's PATH"))
    }

    /// Project files the arguments name: each argument that, joined to the
    /// server's working directory, leads to a regular file inside the
    /// project base. Other arguments are flags, values or files outside the
    /// project and are not hashed.
    ///
    /// Data files are not told apart from code: a database named by
    /// `--db notes.db` is hashed like `server.js`, so each write the server
    /// makes to it changes the entry's digest, and one over 64 MiB makes the
    /// entry invalid.
    fn referenced(&self, cwd: &Path, args: &[OsString]) -> Result<Vec<LaunchFile>, String> {
        let mut files: Vec<LaunchFile> = Vec::new();
        for arg in args.iter().filter(|arg| !arg.is_empty()) {
            let path = normal(&cwd.join(arg));
            let inside = fs::metadata(&path).is_ok_and(|metadata| metadata.is_file())
                && fs::canonicalize(&path).is_ok_and(|canonical| canonical.starts_with(self.base));
            if !inside || files.iter().any(|file| file.path == path) {
                continue;
            }
            if files.len() == MAX_REFERENCED_FILES {
                return Err(format!(
                    "arguments name more than {MAX_REFERENCED_FILES} project files"
                ));
            }
            files.push(
                self.cache
                    .file(&path, MAX_REFERENCED_BYTES)
                    .map_err(|error| error.to_string())?,
            );
        }
        Ok(files)
    }

    /// Executable regular files directly in `.quip/extensions/`, symlinks
    /// resolved. Hidden files, directories and files without an execute bit
    /// are passed over. Each name becomes the `ext__NAME__` tool prefix, so
    /// it must be a valid extension name. A directory with more than 4096
    /// entries or 32 executables defines no extension.
    fn extensions(&mut self, launch: &quip_types::LaunchExtensions) {
        let directory = self.root.join(EXTENSIONS);
        let read = match fs::read_dir(&directory) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            // A `.quip` that is a file holds no extensions and is passed
            // over in silence, as a legacy project directory that is a file is.
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
                if fs::metadata(&directory).is_ok() {
                    self.diagnose(EXTENSIONS, "is not a directory");
                }
                return;
            }
            Err(error) => {
                return self.diagnose(EXTENSIONS, format_args!("cannot be read: {}", error.kind()));
            }
        };
        let mut names = Vec::new();
        for (index, item) in read.enumerate() {
            if index == MAX_DIRECTORY_ENTRIES {
                return self.diagnose(
                    EXTENSIONS,
                    format_args!(
                        "holds more than {MAX_DIRECTORY_ENTRIES} entries; no project extension is used"
                    ),
                );
            }
            let name = match item {
                Ok(item) => item.file_name(),
                Err(error) => {
                    return self
                        .diagnose(EXTENSIONS, format_args!("cannot be read: {}", error.kind()));
                }
            };
            if name.as_encoded_bytes().starts_with(b".") || !executable_file(&directory.join(&name))
            {
                continue;
            }
            match name.into_string() {
                Ok(name) => names.push(name),
                Err(_) => self.diagnose(EXTENSIONS, "an executable's file name is not valid UTF-8"),
            }
        }
        if names.len() > MAX_EXTENSIONS {
            return self.diagnose(
                EXTENSIONS,
                format_args!(
                    "holds more than {MAX_EXTENSIONS} executables; no project extension is used"
                ),
            );
        }
        names.sort();
        for name in names {
            // Never inherit approval of a definition hidden by a CLI path.
            if super::launch_extension_path(launch, &name).is_some() {
                continue;
            }
            let entry = self.extension_entry(&directory.join(&name), name);
            self.entries.push(entry);
        }
    }

    fn extension_entry(&self, path: &Path, name: String) -> ProjectEntry {
        let shown = display_name(&name);
        let id = format!("extension/{shown}");
        let local = path == self.root.join(EXTENSIONS).join(&name);
        let source = if local {
            format!("{EXTENSIONS}/{shown}")
        } else {
            super::launch_extension_label(&shown)
        };
        let state = validate_extension_name(&name)
            .map_err(|_| EXTENSION_NAME_REASON.to_owned())
            .and_then(|()| {
                let executable = self
                    .cache
                    .file(path, MAX_EXECUTABLE_BYTES)
                    .map_err(|error| extension_file_error(&error))?;
                let record =
                    FileRef::new(&executable, self.base).map_err(|error| error.to_string())?;
                // A display label cannot distinguish two files with the
                // same name. Keep the original source in the digest.
                let definition_source = if local {
                    source.as_str()
                } else {
                    path.to_str().ok_or_else(|| NotUtf8.to_string())?
                };
                Ok(resolved(
                    &id,
                    Definition {
                        kind: ResourceKind::Extension,
                        name: &name,
                        source: definition_source,
                        command: None,
                        args: &[],
                        cwd: None,
                        env: &Default::default(),
                        url: None,
                    },
                    Some(record),
                    Vec::new(),
                    ProjectLaunch::Extension(executable),
                ))
            });
        let summary = match &state {
            Ok(resolved) if !local => format!("{source} ({})", resolved.entry_digest),
            _ => source.clone(),
        };
        ProjectEntry {
            id,
            kind: ResourceKind::Extension,
            name: shown,
            summary: display_text(&summary, MAX_SUMMARY_BYTES),
            source,
            state: match state {
                Ok(resolved) => EntryState::Valid(Box::new(resolved)),
                Err(reason) => EntryState::Invalid {
                    reason: display_text(&reason, MAX_REASON_BYTES),
                },
            },
        }
    }

    /// Notes for legacy project files that Quip does not use.
    fn compat_notes(&mut self) {
        for (name, message) in [
            (COMPAT_SETTINGS, "legacy project settings are not used"),
            (COMPAT_EXTENSIONS, "TypeScript extensions are not supported"),
        ] {
            let file = ProjectFile::compat(name);
            if fs::symlink_metadata(self.root.join(&file.path)).is_ok() {
                self.diagnose(&file.shown, message);
            }
        }
    }
}

/// A file error can include the full path of a private symlink target.
pub(crate) fn extension_file_error(error: &LaunchCheckError) -> String {
    match error {
        LaunchCheckError::NotRegular(_) => "extension is not a regular file".into(),
        LaunchCheckError::TooLarge(_) => "extension is too large to verify".into(),
        LaunchCheckError::Unreadable { kind, .. } => format!("cannot read extension ({kind})"),
        LaunchCheckError::ExecutableChanged => error.to_string(),
        LaunchCheckError::ReferencedChanged(_) | LaunchCheckError::Unstable(_) => {
            "extension changed during verification".into()
        }
    }
}

/// Digests a valid entry, whose kind, name and source are its definition's.
fn resolved(
    id: &str,
    definition: Definition<'_>,
    executable: Option<FileRef>,
    referenced: Vec<FileRef>,
    launch: ProjectLaunch,
) -> ResolvedEntry {
    let definition_digest = identity::definition_digest(&definition);
    let entry_digest = identity::entry_digest(&EntryParts {
        kind: definition.kind,
        id,
        source: definition.source,
        definition_digest: &definition_digest,
        executable: executable.as_ref(),
        referenced: &referenced,
    });
    ResolvedEntry {
        executable_digest: executable.as_ref().map(identity::digest),
        referenced_digest: identity::digest(&referenced),
        definition_digest,
        executable,
        referenced,
        entry_digest,
        bare_command: None,
        launch,
    }
}

/// Reads at most `max` bytes of a regular file; `None` when it is missing,
/// also because a folder on its path is a file, which `existsSync` takes for
/// a missing file.
fn read_bounded(path: &Path, max: u64) -> Result<Option<Vec<u8>>, String> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(path)
    {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(format!("cannot be read: {}", error.kind())),
    };
    read_regular(file, max).map(Some)
}

fn read_regular(file: fs::File, max: u64) -> Result<Vec<u8>, String> {
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot be read: {}", error.kind()))?;
    if !metadata.is_file() {
        return Err("is not a regular file".into());
    }
    let too_large = || format!("exceeds {} KiB", max / 1024);
    if metadata.len() > max {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot be read: {}", error.kind()))?;
    if bytes.len() as u64 > max {
        return Err(too_large());
    }
    Ok(bytes)
}

/// The directories of a `PATH` value that a bare command is searched in,
/// in order: the absolute ones. An empty entry, `.` or a relative one names
/// a folder relative to a working directory and would let a project shadow
/// a system command.
fn absolute_entries(path: &OsStr) -> impl Iterator<Item = PathBuf> {
    std::env::split_paths(path).filter(|directory| directory.is_absolute())
}

/// Whether `path` leads to a regular file with an execute bit.
fn executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// Whether both paths lead to the same file.
fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// `path` without `.` components; `..` stays for the kernel to resolve.
fn normal(path: &Path) -> PathBuf {
    path.components().collect()
}

/// `path` with `.` and `..` resolved lexically, as Node's `path.resolve`
/// does; `..` at the root stays at the root.
fn lexical(path: &Path) -> PathBuf {
    let mut output = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if output.parent().is_some() {
                    output.pop();
                }
            }
            other => output.push(other),
        }
    }
    output
}

/// `command` and its arguments as written, joined by spaces, with an
/// argument that is empty or holds whitespace or a quote in double quotes.
fn command_line(command: &str, args: &[String]) -> String {
    std::iter::once(command)
        .chain(args.iter().map(String::as_str))
        .map(|word| {
            if word.is_empty()
                || word.contains(|c: char| c.is_whitespace() || c == '"' || c == '\'')
            {
                format!("\"{}\"", word.replace('\\', "\\\\").replace('"', "\\\""))
            } else {
                word.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests;
