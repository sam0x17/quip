//! The daemon's control socket and the checks before Quip connects to it
//! (CP §3.3, §16).
//!
//! Codex's daemon binds its socket in a per-user directory (in 0.175.0,
//! `/tmp/codex-daemon-<euid>`, mode 0700) and publishes it as a symlink at
//! `$CODEX_HOME/app-server-control/app-server-control.sock`. Quip follows
//! that symlink once, and connects to the socket it names only when the
//! socket's directory belongs to the current user with mode 0700 and the
//! socket belongs to that user too. Only that user can then have bound it.
//! A socket bound at the published path itself, as SSH forwarding would
//! bind it, is not the daemon's, and Codex's own clients refuse it as well.

use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::net::UnixStream;

use crate::error::{Error, Untrusted};

/// The control socket's path under `CODEX_HOME`.
pub const CONTROL_SOCKET: &str = "app-server-control/app-server-control.sock";

/// How long a connect may take before the daemon counts as not running.
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

/// The symlink a daemon for `codex_home` publishes.
pub fn control_socket(codex_home: &Path) -> PathBuf {
    codex_home.join(CONTROL_SOCKET)
}

/// A daemon socket that passed the checks: its real path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedSocket {
    path: PathBuf,
}

impl TrustedSocket {
    /// The socket's resolved path, in the daemon's directory.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Connects within [`CONNECT_TIMEOUT`]. A refused or slow connect means
    /// the daemon isn't running.
    pub(crate) async fn connect(&self) -> Result<UnixStream, Error> {
        match tokio::time::timeout(CONNECT_TIMEOUT, UnixStream::connect(&self.path)).await {
            Ok(Ok(stream)) => Ok(stream),
            Ok(Err(_)) | Err(_) => Err(Error::DaemonNotRunning),
        }
    }
}

/// Checks `codex_home`'s control socket for the current effective user.
pub fn verify(codex_home: &Path) -> Result<TrustedSocket, Error> {
    verify_for(codex_home, rustix::process::geteuid().as_raw())
}

/// Checks `codex_home`'s control socket for the user `uid`.
pub fn verify_for(codex_home: &Path, uid: u32) -> Result<TrustedSocket, Error> {
    let untrusted = |reason| Error::SocketUntrusted(reason);
    let link = control_socket(codex_home);
    let link_metadata = match fs::symlink_metadata(&link) {
        Ok(metadata) => metadata,
        Err(error) if missing(&error) => return Err(Error::DaemonNotRunning),
        Err(_) => return Err(untrusted(Untrusted::Unreadable)),
    };
    if !link_metadata.file_type().is_symlink() {
        return Err(untrusted(Untrusted::NotSymlink));
    }
    let target = fs::read_link(&link).map_err(|_| untrusted(Untrusted::Unreadable))?;
    let target = match link.parent() {
        Some(parent) if target.is_relative() => parent.join(target),
        _ => target,
    };
    let (Some(directory), Some(name)) = (target.parent(), target.file_name()) else {
        return Err(untrusted(Untrusted::NotSymlink));
    };
    // Resolve the directory, not the socket, so that `/tmp` aliases such as
    // macOS's `/private/tmp` resolve and the socket itself is checked as it
    // is, never through another link.
    let directory = match fs::canonicalize(directory) {
        Ok(directory) => directory,
        Err(error) if missing(&error) => return Err(Error::DaemonNotRunning),
        Err(_) => return Err(untrusted(Untrusted::Unreadable)),
    };
    let directory_metadata =
        fs::symlink_metadata(&directory).map_err(|_| untrusted(Untrusted::Unreadable))?;
    if !directory_metadata.is_dir() {
        return Err(untrusted(Untrusted::DirNotDirectory));
    }
    if directory_metadata.uid() != uid {
        return Err(untrusted(Untrusted::DirOwner));
    }
    if directory_metadata.mode() & 0o777 != 0o700 {
        return Err(untrusted(Untrusted::DirMode));
    }
    let path = directory.join(name);
    let socket_metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        // A daemon that exited leaves its symlink behind.
        Err(error) if missing(&error) => return Err(Error::DaemonNotRunning),
        Err(_) => return Err(untrusted(Untrusted::Unreadable)),
    };
    if !socket_metadata.file_type().is_socket() {
        return Err(untrusted(Untrusted::NotSocket));
    }
    if socket_metadata.uid() != uid {
        return Err(untrusted(Untrusted::SocketOwner));
    }
    Ok(TrustedSocket { path })
}

fn missing(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}
