//! Optional tools for chat shells. The saved environment and the updater's
//! own search path must remain independent of the managed commands.

use std::{
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

pub(crate) const UNAVAILABLE: &str =
    "Could not prepare optional ripgrep or jq. Quip will use the commands already on PATH.";

/// Called inside the shell helper. The daemon supplies the owning profile,
/// even when this chat was saved on a different machine.
pub(crate) fn shell_path() -> Option<OsString> {
    let path = env::var_os("PATH")?;
    let state = env::var_os(quip_tools::STATE_DIR_VARIABLE)?;
    append(&path, quip_runtime::utilities::bin_dirs(Path::new(&state)))
}

fn append(path: &OsStr, bins: Vec<PathBuf>) -> Option<OsString> {
    // Preserve a deliberately empty PATH. Appending ":dir" to it would
    // also include the current directory in the search.
    if path.is_empty() || bins.is_empty() {
        return None;
    }
    let mut entries = env::split_paths(path).collect::<Vec<_>>();
    let original = entries.len();
    for bin in bins {
        if bin.is_absolute() && !entries.contains(&bin) {
            entries.push(bin);
        }
    }
    if entries.len() == original {
        return None;
    }
    env::join_paths(entries).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn fallback_path_preserves_user_priority_and_non_utf8_entries() {
        let bins = vec![
            PathBuf::from("/private/Quip tools"),
            PathBuf::from("/private/jq"),
        ];
        let old = OsStr::from_bytes(b"/opt/bin:/local/\xff:/usr/bin");
        let joined = append(old, bins.clone()).unwrap();
        assert_eq!(
            joined.as_bytes(),
            b"/opt/bin:/local/\xff:/usr/bin:/private/Quip tools:/private/jq"
        );
        assert!(append(&joined, bins).is_none());
    }

    #[test]
    fn a_chat_shell_uses_the_saved_command_then_the_private_fallback() {
        use std::{fs, os::unix::fs::PermissionsExt, process::Command};
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("user");
        let private = root.path().join("private bin");
        for bin in [&user, &private] {
            fs::create_dir(bin).unwrap();
            let command = bin.join("rg");
            fs::write(&command, b"#!/bin/sh\nprintf '%s' \"$0\"\n").unwrap();
            fs::set_permissions(command, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let path = append(user.as_os_str(), vec![private.clone()]).unwrap();
        let run = || {
            let output = Command::new("/bin/sh")
                .env_clear()
                .env("PATH", &path)
                .args(["-c", "rg"])
                .output()
                .unwrap();
            assert!(output.status.success());
            output.stdout
        };
        assert_eq!(run(), user.join("rg").as_os_str().as_bytes());
        fs::remove_file(user.join("rg")).unwrap();
        assert_eq!(run(), private.join("rg").as_os_str().as_bytes());
    }

    #[test]
    fn fallback_path_does_not_add_empty_or_ambiguous_entries() {
        assert!(append(OsStr::new(""), vec!["/safe".into()]).is_none());
        for bin in ["", "relative", "/one:/two"] {
            assert!(append(OsStr::new("/usr/bin"), vec![bin.into()]).is_none());
        }
    }
}
