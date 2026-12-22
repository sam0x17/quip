use crate::settings::filesystem::Directory;
use quip_types::CommandId;
use serde::Serialize;
use std::{
    io,
    path::{Component, Path, PathBuf},
};

const SESSIONS: &str = "antigravity-sessions";

/// Retain the exact identity of a new native session before sending a prompt.
/// The caller has verified the workspace and checked both fields for secrets.
/// The remote ID is opaque data. Only the local filename is safe to display.
///
/// Use the private config directory. A new daemon needs its unbound state
/// directory to be empty on first launch.
pub fn save_antigravity_session(
    config: &Path,
    workspace: &Path,
    session_id: &str,
) -> io::Result<PathBuf> {
    #[derive(Serialize)]
    struct Receipt<'a> {
        workspace: &'a str,
        session_id: &'a str,
    }

    let Some(path) = workspace.to_str().filter(|text| {
        workspace.is_absolute()
            && !workspace.components().any(|c| c == Component::ParentDir)
            && !text.chars().any(char::is_control)
    }) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Antigravity needs an absolute UTF-8 workspace path without parent references or control characters.",
        ));
    };
    if session_id.trim().is_empty()
        || session_id.len() > 512
        || session_id.chars().any(char::is_control)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid Antigravity session identifier.",
        ));
    }
    let bytes = serde_json::to_vec(&Receipt {
        workspace: path,
        session_id,
    })?;
    let root = Directory::create(config).map_err(io::Error::other)?;
    let sessions = Directory::create(&root.path().join(SESSIONS)).map_err(io::Error::other)?;
    let name = format!("{}.json", CommandId::new());
    sessions
        .write(&name, &bytes, || Ok(()))
        .map_err(io::Error::other)?;
    Ok(sessions.path().join(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RuntimePaths, Settings, SettingsStore, StateGuard};
    use serde_json::{Value, json};
    use std::{
        ffi::OsStr,
        fs,
        os::unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, PermissionsExt, symlink},
        },
    };

    #[test]
    fn private_receipts_survive_first_launch_and_later_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let paths = RuntimePaths::new(root.join("state"), root.join("config")).unwrap();
        let workspace = root.join("résumé \"work\"");
        fs::create_dir(&workspace).unwrap();
        let opaque = "../outside/\"id\"; $HOME";
        let first = save_antigravity_session(&paths.config, &workspace, opaque).unwrap();
        let sessions = paths.config.join(SESSIONS);
        assert_eq!(first.parent(), Some(sessions.as_path()));
        assert_eq!(first.extension().unwrap(), "json");
        assert!(
            first
                .file_stem()
                .unwrap()
                .to_str()
                .unwrap()
                .parse::<CommandId>()
                .is_ok()
        );
        assert_eq!(fs::metadata(&sessions).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&first).unwrap().mode() & 0o777, 0o600);
        assert!(!paths.state.exists());
        let store = SettingsStore::open(&paths.config).unwrap();
        let settings = store.initialize(Settings::default()).unwrap();
        let _guard = StateGuard::acquire(&paths).unwrap();
        let second = save_antigravity_session(&paths.config, &workspace, "other").unwrap();
        assert_ne!(first, second);
        assert_eq!(store.load().unwrap().stamp, settings.stamp);
        assert_eq!(fs::read_dir(&sessions).unwrap().count(), 2);
        for (receipt, id) in [(first, opaque), (second, "other")] {
            assert_eq!(
                serde_json::from_slice::<Value>(&fs::read(receipt).unwrap()).unwrap(),
                json!({"workspace": workspace, "session_id": id})
            );
        }
    }

    #[test]
    fn failed_publication_leaves_prior_receipt_intact() {
        use quip_types::fault::{Action, Errno, FaultPlan};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let config = root.join("config");
        let first = save_antigravity_session(&config, &root, "first").unwrap();
        let saved = fs::read(&first).unwrap();
        let sessions = config.join(SESSIONS);
        let _guard = FaultPlan::new()
            .at("settings.write.before_rename", Action::Error(Errno::Enospc))
            .scoped(&sessions)
            .install();
        assert!(save_antigravity_session(&config, &root, "second").is_err());
        assert_eq!(fs::read_dir(sessions).unwrap().count(), 1);
        assert_eq!(fs::read(first).unwrap(), saved);
    }

    #[test]
    fn invalid_identity_does_not_create_storage() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        for path in [
            Path::new("relative"),
            Path::new("/project/../other"),
            Path::new("/project\nother"),
            Path::new(OsStr::from_bytes(b"/project/\xff")),
        ] {
            let error = save_antigravity_session(&config, path, "opaque-id").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(!error.to_string().contains("opaque-id"));
        }
        for id in ["  ", "bad\nid", &"x".repeat(513)] {
            assert!(save_antigravity_session(&config, temp.path(), id).is_err());
        }
        assert!(!config.exists());
    }

    #[test]
    fn refuses_redirected_or_shared_directories() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let sessions = config.join(SESSIONS);
        let other = temp.path().join("other");
        Directory::create(&other).unwrap();
        for directory in [&config, &sessions] {
            symlink(&other, directory).unwrap();
            assert!(save_antigravity_session(&config, temp.path(), "opaque-id").is_err());
            assert_eq!(fs::read_dir(&other).unwrap().count(), 0);
            fs::remove_file(directory).unwrap();
            fs::create_dir(directory).unwrap();
            fs::set_permissions(directory, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(save_antigravity_session(&config, temp.path(), "opaque-id").is_err());
            assert_eq!(fs::read_dir(directory).unwrap().count(), 0);
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
}
