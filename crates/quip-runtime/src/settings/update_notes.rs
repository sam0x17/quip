//! Per-profile terminal acknowledgments, independent of settings.toml.

use super::{SettingsError, SettingsResult, filesystem::Directory};
use std::path::Path;

const MARKER: &str = "update-notes-dismissed";

fn read(directory: &Directory) -> SettingsResult<u64> {
    // A decimal u64 and a trailing newline.
    let Some(bytes) = directory.read(MARKER, 21)? else {
        return Ok(0);
    };
    serde_json::from_slice(&bytes)
        .map_err(|_| SettingsError::Invalid("invalid update notes marker"))
}

/// Opening a terminal never creates the profile or a lock file.
pub fn dismissed_through(config: &Path) -> SettingsResult<u64> {
    let Some(directory) = Directory::open(config)? else {
        return Ok(0);
    };
    read(&directory)
}

/// Recheck under the lock so an older terminal cannot roll back a dismissal.
pub fn dismiss_through(config: &Path, edition: u64) -> SettingsResult<()> {
    let directory = Directory::create(config)?;
    let _lock = directory.try_lock("update-notes.lock")?;
    if read(&directory)? < edition {
        directory.write(MARKER, format!("{edition}\n").as_bytes(), || Ok(()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::MetadataExt};

    #[test]
    fn reads_are_passive_and_dismissals_are_private_to_the_profile() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        assert_eq!(dismissed_through(&config).unwrap(), 0);
        assert!(!config.exists());
        Directory::create(&config).unwrap();
        assert_eq!(dismissed_through(&config).unwrap(), 0);
        assert_eq!(fs::read_dir(&config).unwrap().count(), 0);

        dismiss_through(&config, u64::MAX).unwrap();
        assert_eq!(dismissed_through(&config).unwrap(), u64::MAX);
        let marker = config.join(MARKER).metadata().unwrap();
        assert_eq!(marker.mode() & 0o777, 0o600);
        assert_eq!(dismissed_through(&root.path().join("other")).unwrap(), 0);
        assert!(!config.join("settings.toml").exists());
    }

    #[test]
    fn a_busy_lock_does_not_block_and_stale_terminals_keep_the_highest_edition() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let directory = Directory::create(&config).unwrap();
        let lock = directory.lock("update-notes.lock").unwrap();
        assert!(dismiss_through(&config, 3).is_err());
        assert_eq!(dismissed_through(&config).unwrap(), 0);
        drop(lock);
        dismiss_through(&config, 5).unwrap();
        dismiss_through(&config, 2).unwrap();
        assert_eq!(dismissed_through(&config).unwrap(), 5);
    }

    #[test]
    fn refuses_to_read_or_replace_a_symlinked_marker() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let directory = Directory::create(&config).unwrap();
        directory.write("other", b"1", || Ok(())).unwrap();
        std::os::unix::fs::symlink("other", config.join(MARKER)).unwrap();
        assert!(dismissed_through(&config).is_err());
        assert!(dismiss_through(&config, 2).is_err());
        assert!(config.join(MARKER).is_symlink());
        assert_eq!(fs::read(config.join("other")).unwrap(), b"1");
    }
}
