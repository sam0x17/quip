//! Removal of previous engine generation directories.
//!
//! Each managed engine start creates `<lease dir>/generation-<id>`. Once the
//! new engine holds the lease and is healthy, no other generation in that
//! directory can belong to a running engine, so previous ones can go.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};

const PREFIX: &str = "generation-";

/// Remove previous generation directories in `parent`, keeping `current` and
/// the `keep_previous` most recently modified others. Call only while the new
/// engine holds the lease in `parent`.
///
/// Entries that are not real directories named `generation-*`, including
/// symlinks, are never touched, and directory removal does not follow the
/// symlinks inside a generation. A failure is written to the service log and
/// the rest are still removed.
pub(crate) fn prune_previous(parent: &Path, current: &Path, keep_previous: usize, engine: &str) {
    for (path, error) in prune_with(parent, current, keep_previous, |path| {
        fs::remove_dir_all(path)
    }) {
        eprintln!(
            "quip: could not remove previous {engine} generation {}: {error}",
            path.display()
        );
    }
}

/// Returns the paths that could not be removed.
fn prune_with(
    parent: &Path,
    current: &Path,
    keep_previous: usize,
    mut remove: impl FnMut(&Path) -> io::Result<()>,
) -> Vec<(PathBuf, io::Error)> {
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) => return vec![(parent.to_owned(), error)],
    };
    let current = current.file_name();
    let mut previous: Vec<(SystemTime, PathBuf)> = Vec::new();
    let mut failures = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                failures.push((parent.to_owned(), error));
                continue;
            }
        };
        let name = entry.file_name();
        if Some(name.as_os_str()) == current
            || !name.to_str().is_some_and(|name| name.starts_with(PREFIX))
        {
            continue;
        }
        // `DirEntry::metadata` does not follow a symlink.
        match entry.metadata() {
            Ok(meta) if meta.is_dir() => previous.push((
                meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                entry.path(),
            )),
            Ok(_) => {}
            Err(error) => failures.push((entry.path(), error)),
        }
    }
    previous.sort_by(|left, right| right.cmp(left));
    for (_, path) in previous.into_iter().skip(keep_previous) {
        if let Err(error) = remove(&path) {
            failures.push((path, error));
        }
    }
    failures
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{File, FileTimes},
        os::unix::fs::symlink,
        time::Duration,
    };

    fn generation(parent: &Path, name: &str, age_seconds: u64) -> PathBuf {
        let path = parent.join(name);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("models.ini"), b"preset").unwrap();
        let modified = SystemTime::now() - Duration::from_secs(age_seconds);
        File::open(&path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(modified))
            .unwrap();
        path
    }

    #[test]
    fn previous_generations_go_and_everything_else_stays() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("managed-llama");
        fs::create_dir(&parent).unwrap();
        let weights = root.path().join("weights");
        fs::create_dir(&weights).unwrap();
        fs::write(weights.join("model.gguf"), b"weights").unwrap();
        let old = generation(&parent, "generation-old", 300);
        symlink(&weights, old.join("weights")).unwrap();
        let older = generation(&parent, "generation-older", 600);
        let current = generation(&parent, "generation-current", 0);
        fs::write(parent.join("engine.lock"), b"").unwrap();
        fs::write(parent.join("generation-file"), b"not a directory").unwrap();
        symlink(&weights, parent.join("generation-link")).unwrap();
        let probe = parent.join("probe-run");
        fs::create_dir(&probe).unwrap();
        generation(&probe, "generation-probe", 900);

        assert!(prune_with(&parent, &current, 0, |path| fs::remove_dir_all(path)).is_empty());

        assert!(!old.exists() && !older.exists());
        assert!(current.join("models.ini").exists());
        assert!(parent.join("engine.lock").exists());
        assert!(parent.join("generation-file").exists());
        assert!(fs::symlink_metadata(parent.join("generation-link")).is_ok());
        assert!(probe.join("generation-probe/models.ini").exists());
        // Removing a generation does not follow its links to the weights.
        assert!(weights.join("model.gguf").exists());
    }

    #[test]
    fn keeps_the_newest_previous_generations_when_asked() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path();
        let current = generation(parent, "generation-current", 0);
        let newest = generation(parent, "generation-a", 100);
        let middle = generation(parent, "generation-b", 200);
        let oldest = generation(parent, "generation-c", 300);

        assert!(prune_with(parent, &current, 2, |path| fs::remove_dir_all(path)).is_empty());

        assert!(current.exists() && newest.exists() && middle.exists());
        assert!(!oldest.exists());
    }

    /// oMLX keeps three previous generations for their logs. The current one
    /// stays even when its directory is the oldest, as after a clock change.
    #[test]
    fn the_current_generation_stays_beside_the_three_newest_previous_ones() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path();
        let current = generation(parent, "generation-current", 900);
        let kept: Vec<_> = (1..=3)
            .map(|age| generation(parent, &format!("generation-kept-{age}"), age * 100))
            .collect();
        let removed: Vec<_> = (4..=5)
            .map(|age| generation(parent, &format!("generation-removed-{age}"), age * 100))
            .collect();

        assert!(prune_with(parent, &current, 3, |path| fs::remove_dir_all(path)).is_empty());

        assert!(current.join("models.ini").exists());
        assert!(kept.iter().all(|path| path.exists()));
        assert!(removed.iter().all(|path| !path.exists()));
    }

    #[test]
    fn a_failed_removal_is_reported_and_the_rest_still_go() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path();
        let current = generation(parent, "generation-current", 0);
        let stuck = generation(parent, "generation-stuck", 100);
        let other = generation(parent, "generation-other", 200);

        let failures = prune_with(parent, &current, 0, |path| {
            if path == stuck {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            } else {
                fs::remove_dir_all(path)
            }
        });

        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].0, stuck);
        assert_eq!(failures[0].1.kind(), io::ErrorKind::PermissionDenied);
        assert!(stuck.exists() && current.exists());
        assert!(!other.exists());
        // The logging wrapper never fails the start that called it.
        prune_previous(&parent.join("missing"), &current, 0, "llama.cpp");
    }
}
