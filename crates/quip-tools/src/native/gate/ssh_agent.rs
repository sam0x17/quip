//! OpenSSH gives a local agent a fresh socket name when it restarts.
//! Keep the saved chat environment intact and resolve the socket at exec.
use std::{
    env, fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    process::Command,
};

pub(super) fn refresh(command: &mut Command) {
    let Some(saved) = env::var_os("SSH_AUTH_SOCK") else {
        return;
    };
    if let Some(home) = env::var_os("HOME")
        && let Some(socket) = replacement(Path::new(&home), Path::new(&saved))
    {
        // The previous process ID might now belong to an unrelated process.
        command
            .env("SSH_AUTH_SOCK", socket)
            .env_remove("SSH_AGENT_PID");
    }
}

/// Only a missing default socket qualifies. Never guess among agents,
/// follow links, or substitute a local agent for an SSH forwarded socket.
fn replacement(home: &Path, saved: &Path) -> Option<PathBuf> {
    let ssh = home.join(".ssh");
    let directory = ssh.join("agent");
    if !home.is_absolute() || saved.parent()? != directory {
        return None;
    }
    let host = host_tag(saved)?;
    if fs::symlink_metadata(saved).err()?.kind() != io::ErrorKind::NotFound {
        return None;
    }
    let uid = rustix::process::geteuid().as_raw();
    for (path, forbidden) in [(home, 0o022), (&ssh, 0o022), (&directory, 0o077)] {
        let meta = fs::symlink_metadata(path).ok()?;
        if !meta.is_dir() || meta.uid() != uid || meta.mode() & forbidden != 0 {
            return None;
        }
    }
    let mut found = None;
    for (index, entry) in fs::read_dir(directory).ok()?.enumerate() {
        // A partial scan cannot establish uniqueness.
        if index >= 256 {
            return None;
        }
        let path = entry.ok()?.path();
        if host_tag(&path) != Some(host) {
            continue;
        }
        let meta = fs::symlink_metadata(&path).ok()?;
        if found.is_some()
            || !meta.file_type().is_socket()
            || meta.uid() != uid
            || meta.mode() & 0o077 != 0
        {
            return None;
        }
        found = Some(path);
    }
    found
}

/// OpenSSH's default s.<host hash>.agent.<random suffix> layout.
fn host_tag(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?.strip_prefix("s.")?;
    let (host, suffix) = name.split_once(".agent.")?;
    let valid = |part: &str| part.len() == 10 && part.bytes().all(|b| b.is_ascii_alphanumeric());
    (valid(host) && valid(suffix)).then_some(host)
}
