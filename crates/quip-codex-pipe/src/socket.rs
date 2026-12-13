//! The daemon's control socket and the checks before Quip connects to it
//! (CP §3.3, §16).
//!
//! Codex 0.175.0's daemon binds its socket in the shared per-user directory
//! `<realpath of /tmp>/codex-daemon-<euid>` (mode 0700), under a name that is
//! the SHA-256 of the canonical rendezvous path,
//! `$CODEX_HOME/app-server-control/app-server-control.sock`, and publishes it
//! as a symlink at that rendezvous path. Quip accepts the symlink only when it
//! names exactly that socket, as Codex's own clients do
//! (`verified_local_daemon_socket`): the name binds the socket to this
//! `CODEX_HOME` before anything connects, so a link copied from another home,
//! or pointing anywhere else the user owns, is refused without a connect. The
//! shared directory must be a real directory (not a link) owned by the current
//! user with mode 0700, and the socket must be a socket that user owns. Only
//! that user can then have bound it. A socket bound at the rendezvous path
//! itself, as SSH forwarding would bind it, is not the daemon's either.

use std::fs::{self, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::net::UnixStream;

use crate::error::{Error, Untrusted};

/// The control socket's path under `CODEX_HOME`.
pub const CONTROL_SOCKET: &str = "app-server-control/app-server-control.sock";

/// How long a connect may take before the daemon counts as not running.
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

/// The directory Codex resolves, then puts the shared daemon directory in.
const TEMPORARY_ROOT: &str = "/tmp";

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
    /// The socket's path in the shared daemon directory.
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

/// Checks `codex_home`'s control socket for the current effective user,
/// against Codex's shared daemon directory under `/tmp`.
pub fn verify(codex_home: &Path) -> Result<TrustedSocket, Error> {
    let root = match fs::canonicalize(TEMPORARY_ROOT) {
        Ok(root) => root,
        Err(_) => return Err(Error::SocketUntrusted(Untrusted::Unreadable)),
    };
    check(codex_home, &root, rustix::process::geteuid().as_raw())
}

/// [`verify`] with the shared daemon directory under `temporary_root`
/// instead of `/tmp`, and for the user `uid`, so that tests never touch the
/// real `/tmp/codex-daemon-<uid>`. Only the `test-support` feature, which
/// the crate's connection and socket tests require, has it.
#[cfg(feature = "test-support")]
pub fn verify_in(
    codex_home: &Path,
    temporary_root: &Path,
    uid: u32,
) -> Result<TrustedSocket, Error> {
    let root = fs::canonicalize(temporary_root)
        .map_err(|_| Error::SocketUntrusted(Untrusted::Unreadable))?;
    check(codex_home, &root, uid)
}

/// Where a daemon for the rendezvous path `link` binds its socket:
/// `<root>/codex-daemon-<uid>/<hex SHA-256 of the canonical link path>`, as
/// Codex 0.175.0's `protected_socket_path` names it. `root` is canonical.
#[cfg(any(test, feature = "test-support"))]
pub fn protected_path(link: &Path, root: &Path, uid: u32) -> io::Result<PathBuf> {
    protected(link, &daemon_directory(root, uid))
}

fn daemon_directory(root: &Path, uid: u32) -> PathBuf {
    root.join(format!("codex-daemon-{uid}"))
}

fn protected(link: &Path, directory: &Path) -> io::Result<PathBuf> {
    let (Some(parent), Some(name)) = (link.parent(), link.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let canonical = fs::canonicalize(parent)?.join(name);
    let digest = Sha256::digest(canonical.as_os_str().as_bytes());
    Ok(directory.join(hex(&digest)))
}

fn hex(digest: &[u8]) -> String {
    let mut text = String::with_capacity(digest.len() * 2);
    for byte in digest {
        text.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        text.push(char::from(b"0123456789abcdef"[usize::from(byte & 15)]));
    }
    text
}

fn check(codex_home: &Path, root: &Path, uid: u32) -> Result<TrustedSocket, Error> {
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
    let directory = daemon_directory(root, uid);
    let expected = protected(&link, &directory).map_err(|_| untrusted(Untrusted::Unreadable))?;
    // Compared as written, as Codex compares it: a relative link, or one
    // through any other path to the same place, isn't the daemon's.
    let target = fs::read_link(&link).map_err(|_| untrusted(Untrusted::Unreadable))?;
    if target != expected {
        return Err(untrusted(Untrusted::WrongTarget));
    }
    // Not followed: the shared directory must itself be the directory.
    match fs::symlink_metadata(&directory) {
        Ok(metadata) => check_directory(&metadata, uid).map_err(untrusted)?,
        // `/tmp` was cleared, after a reboot for one.
        Err(error) if missing(&error) => return Err(Error::DaemonNotRunning),
        Err(_) => return Err(untrusted(Untrusted::Unreadable)),
    }
    match fs::symlink_metadata(&expected) {
        Ok(metadata) => check_socket(&metadata, uid).map_err(untrusted)?,
        // A daemon that exited leaves its symlink behind.
        Err(error) if missing(&error) => return Err(Error::DaemonNotRunning),
        Err(_) => return Err(untrusted(Untrusted::Unreadable)),
    }
    Ok(TrustedSocket { path: expected })
}

/// The shared directory, as Codex checks it at bind time.
fn check_directory(metadata: &Metadata, uid: u32) -> Result<(), Untrusted> {
    if !metadata.is_dir() {
        return Err(Untrusted::DirNotDirectory);
    }
    if metadata.uid() != uid {
        return Err(Untrusted::DirOwner);
    }
    if metadata.mode() & 0o777 != 0o700 {
        return Err(Untrusted::DirMode);
    }
    Ok(())
}

/// The socket itself, from metadata that didn't follow a link.
fn check_socket(metadata: &Metadata, uid: u32) -> Result<(), Untrusted> {
    if !metadata.file_type().is_socket() {
        return Err(Untrusted::NotSocket);
    }
    if metadata.uid() != uid {
        return Err(Untrusted::SocketOwner);
    }
    Ok(())
}

fn missing(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_protected_name_is_the_sha256_of_the_canonical_link_path() {
        assert_eq!(
            hex(&Sha256::digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let home = tempfile::tempdir().unwrap();
        let control = home.path().join("app-server-control");
        fs::create_dir(&control).unwrap();
        let alias = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(home.path(), alias.path().join("h")).unwrap();
        let root = Path::new("/r");
        let direct = protected_path(&control.join("app-server-control.sock"), root, 501).unwrap();
        let aliased =
            protected_path(&alias.path().join("h").join(CONTROL_SOCKET), root, 501).unwrap();
        assert_eq!(
            direct, aliased,
            "a home reached through a link names the same socket"
        );
        let canonical = fs::canonicalize(&control)
            .unwrap()
            .join("app-server-control.sock");
        let digest = Sha256::digest(canonical.as_os_str().as_bytes());
        assert_eq!(direct, root.join("codex-daemon-501").join(hex(&digest)));
    }

    #[test]
    fn owners_other_than_the_user_are_refused() {
        // Changing an owner needs root; these check the comparisons with a
        // uid that isn't the owner's instead.
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let socket = fs::symlink_metadata(&socket).unwrap();
        let me = socket.uid();
        assert_eq!(check_socket(&socket, me), Ok(()));
        assert_eq!(
            check_socket(&socket, me.wrapping_add(1)),
            Err(Untrusted::SocketOwner)
        );

        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let directory = fs::symlink_metadata(dir.path()).unwrap();
        assert_eq!(check_directory(&directory, me), Ok(()));
        assert_eq!(
            check_directory(&directory, me.wrapping_add(1)),
            Err(Untrusted::DirOwner)
        );
        let file = dir.path().join("f");
        fs::write(&file, b"").unwrap();
        assert_eq!(
            check_socket(&fs::symlink_metadata(&file).unwrap(), me),
            Err(Untrusted::NotSocket)
        );
        assert_eq!(
            check_directory(&fs::symlink_metadata(&file).unwrap(), me),
            Err(Untrusted::DirNotDirectory)
        );
    }
}
