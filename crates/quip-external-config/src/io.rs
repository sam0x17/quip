//! Injected inputs: file reads, the environment view and the platform.

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fmt,
    fs::File,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

/// What a path names, after following symlinks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    File,
    Directory,
    Other,
}

/// A failed bounded read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    NotFound,
    /// The file is longer than the caller's limit. Nothing was returned.
    TooLarge,
    /// The path is not a regular file.
    NotAFile,
    Io(io::ErrorKind),
}

impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::NotFound,
            kind => Self::Io(kind),
        }
    }
}

/// Read-only file access for the resolvers. Paths are absolute. Tests and
/// sandboxes re-root them with [`RootedFs`].
pub trait Fs {
    /// Reads a regular file of at most `limit` bytes.
    fn read(&self, path: &Path, limit: u64) -> Result<Vec<u8>, ReadError>;
    /// Reports what `path` names, following symlinks.
    fn kind(&self, path: &Path) -> io::Result<FileKind>;
    /// Resolves `path` like `realpath`.
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;
}

/// The real file system.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealFs;

impl Fs for RealFs {
    fn read(&self, path: &Path, limit: u64) -> Result<Vec<u8>, ReadError> {
        read_limited(path, limit)
    }

    fn kind(&self, path: &Path) -> io::Result<FileKind> {
        kind_of(path)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }
}

/// A file system whose absolute paths resolve under `root`, so `/etc/x`
/// reads `<root>/etc/x`. Symlinks that leave the root are refused.
#[derive(Clone, Debug)]
pub struct RootedFs {
    root: PathBuf,
}

impl RootedFs {
    /// `root` must exist; it is canonicalized once here.
    pub fn new(root: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self {
            root: std::fs::canonicalize(root)?,
        })
    }

    /// The host path that `path` maps to.
    pub fn host_path(&self, path: &Path) -> PathBuf {
        let mut mapped = self.root.clone();
        for component in path.components() {
            match component {
                Component::Normal(part) => mapped.push(part),
                Component::ParentDir => mapped.push(".."),
                Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
            }
        }
        mapped
    }

    fn inside(&self, host: &Path) -> io::Result<PathBuf> {
        let canonical = std::fs::canonicalize(host)?;
        let relative = canonical
            .strip_prefix(&self.root)
            .map_err(|_| io::Error::new(io::ErrorKind::PermissionDenied, "path leaves the root"))?;
        Ok(Path::new("/").join(relative))
    }
}

impl Fs for RootedFs {
    fn read(&self, path: &Path, limit: u64) -> Result<Vec<u8>, ReadError> {
        let host = self.host_path(path);
        self.inside(&host)?;
        read_limited(&host, limit)
    }

    fn kind(&self, path: &Path) -> io::Result<FileKind> {
        let host = self.host_path(path);
        self.inside(&host)?;
        kind_of(&host)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        self.inside(&self.host_path(path))
    }
}

fn kind_of(path: &Path) -> io::Result<FileKind> {
    let metadata = std::fs::metadata(path)?;
    Ok(if metadata.is_file() {
        FileKind::File
    } else if metadata.is_dir() {
        FileKind::Directory
    } else {
        FileKind::Other
    })
}

fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>, ReadError> {
    // Check the type first so a FIFO planted where a config file belongs
    // cannot block the open.
    let metadata = std::fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(ReadError::NotAFile);
    }
    if metadata.len() > limit {
        return Err(ReadError::TooLarge);
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(ReadError::TooLarge);
    }
    Ok(bytes)
}

/// A snapshot of environment variables: the invoking shell's for client
/// commands, a chat's captured snapshot for the daemon. `Debug` prints names
/// only, because values can be credentials.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct EnvView {
    variables: BTreeMap<OsString, OsString>,
}

impl EnvView {
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a view from name and value pairs; a later pair wins.
    pub fn from_vars<I, K, V>(variables: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        Self {
            variables: variables
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        }
    }

    /// Returns a copy with `name` set to `value`.
    pub fn with(mut self, name: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.variables.insert(name.into(), value.into());
        self
    }

    /// Returns a copy without `name`.
    pub fn without(mut self, name: impl AsRef<OsStr>) -> Self {
        self.variables.remove(name.as_ref());
        self
    }

    pub fn get_os(&self, name: &str) -> Option<&OsStr> {
        self.variables
            .get(OsStr::new(name))
            .map(OsString::as_os_str)
    }

    /// The value when it is valid UTF-8.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.get_os(name).and_then(OsStr::to_str)
    }

    /// The value when it is set and not empty.
    pub fn non_empty(&self, name: &str) -> Option<&OsStr> {
        self.get_os(name).filter(|value| !value.is_empty())
    }

    pub fn names(&self) -> impl Iterator<Item = &OsStr> {
        self.variables.keys().map(OsString::as_os_str)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&OsStr, &OsStr)> {
        self.variables
            .iter()
            .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
    }

    pub fn len(&self) -> usize {
        self.variables.len()
    }

    pub fn is_empty(&self) -> bool {
        self.variables.is_empty()
    }
}

impl fmt::Debug for EnvView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvView")
            .field("names", &self.variables.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// The operating system whose paths and rules apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    MacOs,
    Linux,
}

impl Platform {
    /// The platform this binary was built for.
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }
}
