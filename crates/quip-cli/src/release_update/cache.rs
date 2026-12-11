//! The release check's private files under `<state>/release-update/`:
//! `check.json` (the cached index and the skipped version), its write lock,
//! the locks that keep one refresh and one install at a time, and the
//! install's `build-*` directories.

use super::index::{self, Answer, Release};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use tempfile::TempDir;

const FORMAT: u32 = 1;
const CACHE: &str = "check.json";
const CACHE_LIMIT: u64 = 256 * 1024;
const DAY_MS: u64 = 24 * 60 * 60 * 1000;
const RETRY_MS: u64 = 60 * 60 * 1000;
const ERROR_LIMIT: usize = 200;
const BUILD: &str = "build-";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Cache {
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) checked_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) attempted_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) rustc: Option<String>,
    #[serde(default)]
    pub(super) releases: Vec<Release>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) skipped: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) last_error: Option<String>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            version: FORMAT,
            checked_at_ms: None,
            attempted_at_ms: None,
            etag: None,
            rustc: None,
            releases: Vec::new(),
            skipped: None,
            last_error: None,
        }
    }
}

impl Cache {
    /// A check is due a day after the last answer, and an hour after the
    /// last attempt. A time in the future means the clock moved back.
    pub(super) fn due(&self, now: u64) -> bool {
        let stale =
            |at: Option<u64>, interval: u64| at.is_none_or(|at| at > now || now - at >= interval);
        stale(self.checked_at_ms, DAY_MS) && stale(self.attempted_at_ms, RETRY_MS)
    }

    /// The release to offer `current`, unless the user skipped it or a
    /// newer one.
    pub(super) fn offer(&self, current: &Version) -> Option<Version> {
        let offer = index::select(&self.releases, current, self.rustc.as_deref())?;
        let skipped = self.skipped.as_deref().and_then(|v| Version::parse(v).ok());
        skipped
            .is_none_or(|skipped| offer.cmp_precedence(&skipped).is_gt())
            .then_some(offer)
    }

    /// Whether the index still lists `version` as a non-yanked release.
    pub(super) fn lists(&self, version: &Version) -> bool {
        self.releases
            .iter()
            .any(|release| Version::parse(&release.version).is_ok_and(|listed| listed == *version))
    }

    pub(super) fn record(&mut self, answer: Result<Answer, String>, now: u64) {
        match answer {
            Ok(Answer::Releases { releases, etag }) => {
                self.releases = releases;
                self.etag = etag;
            }
            Ok(Answer::NotModified) => {}
            Ok(Answer::Missing) => {
                self.releases.clear();
                self.etag = None;
            }
            Err(error) => {
                let error: String = error
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(ERROR_LIMIT)
                    .collect();
                self.last_error = Some(error);
                return;
            }
        }
        self.checked_at_ms = Some(now);
        self.last_error = None;
    }
}

/// An exclusive `flock` on one of the lock files, released when dropped.
pub(super) struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        // Unlock before closing. While another thread starts a process
        // (posix_spawn, or fork until exec), the child holds a reference to
        // every open file description, close-on-exec ones included. Closing
        // alone then leaves the lock held until the child's exec, tens of
        // milliseconds on a loaded machine, and another Quip finds it busy.
        let _ = self.0.unlock();
    }
}

/// Proof that this process holds `install.lock`, until it is dropped.
pub(super) struct InstallLock {
    _lock: Lock,
}

/// The release check's directory. It exists only once the state directory
/// is bound: an unbound one must stay empty for `quip setup` or the daemon.
#[derive(Clone, Debug)]
pub(super) struct Store {
    directory: PathBuf,
}

impl Store {
    pub(super) fn open(state: &Path) -> Option<Self> {
        state
            .join("binding.json")
            .try_exists()
            .unwrap_or(false)
            .then(|| Self {
                directory: state.join("release-update"),
            })
    }

    pub(super) fn directory(&self) -> io::Result<&Path> {
        match fs::DirBuilder::new().mode(0o700).create(&self.directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        Ok(&self.directory)
    }

    /// A missing, oversized, unreadable or other-format file reads as empty.
    pub(super) fn load(&self) -> Cache {
        let read = || -> io::Result<Vec<u8>> {
            let mut bytes = Vec::new();
            File::open(self.directory.join(CACHE))?
                .take(CACHE_LIMIT + 1)
                .read_to_end(&mut bytes)?;
            Ok(bytes)
        };
        read()
            .ok()
            .filter(|bytes| bytes.len() as u64 <= CACHE_LIMIT)
            .and_then(|bytes| serde_json::from_slice::<Cache>(&bytes).ok())
            .filter(|cache| cache.version == FORMAT)
            .unwrap_or_default()
    }

    /// Read, change and replace the cache under its lock, so concurrent
    /// launches merge their changes. Returns the cache as written.
    pub(super) fn update(&self, change: impl FnOnce(&mut Cache)) -> io::Result<Cache> {
        let file = self.lock_file("check.lock")?;
        file.lock()?;
        let _lock = Lock(file);
        let before = self.load();
        let mut cache = before.clone();
        change(&mut cache);
        if cache != before {
            // Writers hold the lock, so one temporary name is enough, and a
            // leftover from an interrupted write is replaced.
            let directory = self.directory()?;
            let temporary = directory.join("check.json.tmp");
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&serde_json::to_vec_pretty(&cache)?)?;
            file.sync_all()?;
            fs::rename(&temporary, directory.join(CACHE))?;
            File::open(directory)?.sync_all()?;
        }
        Ok(cache)
    }

    /// Held for the whole background request; `None` while another process
    /// holds it.
    pub(super) fn try_refresh_lock(&self) -> io::Result<Option<Lock>> {
        self.try_lock("refresh.lock")
    }

    /// Held from **Update now** until the process exits or re-executes.
    pub(super) fn try_install_lock(&self) -> io::Result<Option<InstallLock>> {
        Ok(self
            .try_lock("install.lock")?
            .map(|lock| InstallLock { _lock: lock }))
    }

    /// A new, empty build directory. Holding the install lock means no build
    /// is running, so every other `build-*` directory was left by an install
    /// that was killed (SIGHUP, SIGTERM, a crash), and is removed first.
    pub(super) fn build_directory(&self, _installing: &InstallLock) -> io::Result<TempDir> {
        let directory = self.directory()?;
        for entry in fs::read_dir(directory)?.flatten() {
            if entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(BUILD.as_bytes())
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
            {
                // A directory that cannot be removed does not stop the build.
                let _ = fs::remove_dir_all(entry.path());
            }
        }
        tempfile::Builder::new().prefix(BUILD).tempdir_in(directory)
    }

    fn try_lock(&self, name: &str) -> io::Result<Option<Lock>> {
        let file = self.lock_file(name)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Lock(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    fn lock_file(&self, name: &str) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.directory()?.join(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_765_400_000_000;
    const HOUR: u64 = 60 * 60 * 1000;

    fn bound() -> (tempfile::TempDir, Store) {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("binding.json"), "{}").unwrap();
        let store = Store::open(temp.path()).unwrap();
        (temp, store)
    }

    fn releases(versions: &[&str]) -> Vec<Release> {
        versions
            .iter()
            .map(|version| Release {
                version: (*version).into(),
                rust_version: None,
            })
            .collect()
    }

    #[test]
    fn an_unbound_state_directory_gets_no_files() {
        let temp = tempfile::tempdir().unwrap();
        assert!(Store::open(temp.path()).is_none());
        assert!(Store::open(&temp.path().join("missing")).is_none());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[test]
    fn round_trips_and_reads_damaged_files_as_empty() {
        let (_temp, store) = bound();
        assert_eq!(store.load(), Cache::default());
        let written = store
            .update(|cache| {
                cache.checked_at_ms = Some(NOW);
                cache.etag = Some("\"e\"".into());
                cache.rustc = Some("1.92.0".into());
                cache.releases = releases(&["0.1.0", "0.1.2"]);
                cache.skipped = Some("0.1.2".into());
            })
            .unwrap();
        assert_eq!(store.load(), written);
        let file = store.directory().unwrap().join(CACHE);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(store.directory().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        for damaged in [
            b"{not json".to_vec(),
            br#"{"version": 2, "releases": []}"#.to_vec(),
            vec![b' '; CACHE_LIMIT as usize + 1],
        ] {
            fs::write(&file, damaged).unwrap();
            assert_eq!(store.load(), Cache::default());
        }
        // A later write replaces the damaged file.
        store
            .update(|cache| cache.skipped = Some("0.2.0".into()))
            .unwrap();
        assert_eq!(store.load().skipped.as_deref(), Some("0.2.0"));
    }

    #[test]
    fn a_check_is_due_daily_and_an_hour_after_an_attempt() {
        let cache = |checked: Option<u64>, attempted: Option<u64>| Cache {
            checked_at_ms: checked,
            attempted_at_ms: attempted,
            ..Cache::default()
        };
        assert!(cache(None, None).due(NOW));
        assert!(!cache(Some(NOW - 23 * HOUR), None).due(NOW));
        assert!(cache(Some(NOW - 24 * HOUR), None).due(NOW));
        assert!(cache(Some(NOW + HOUR), None).due(NOW));
        assert!(!cache(Some(NOW - 25 * HOUR), Some(NOW - HOUR / 2)).due(NOW));
        assert!(cache(Some(NOW - 25 * HOUR), Some(NOW - HOUR)).due(NOW));
        assert!(cache(None, Some(NOW + 1)).due(NOW));
        assert!(!cache(None, Some(NOW - 1)).due(NOW));
    }

    #[test]
    fn records_each_answer() {
        let mut cache = Cache {
            releases: releases(&["0.1.0"]),
            etag: Some("\"old\"".into()),
            ..Cache::default()
        };
        cache.record(Err("could not connect\n\u{1b}[2J".into()), NOW);
        assert_eq!(cache.releases, releases(&["0.1.0"]));
        assert_eq!(cache.checked_at_ms, None);
        assert_eq!(cache.last_error.as_deref(), Some("could not connect[2J"));
        cache.record(Ok(Answer::NotModified), NOW);
        assert_eq!(
            (
                cache.releases.len(),
                cache.checked_at_ms,
                cache.last_error.is_none()
            ),
            (1, Some(NOW), true)
        );
        cache.record(
            Ok(Answer::Releases {
                releases: releases(&["0.1.0", "0.2.0"]),
                etag: None,
            }),
            NOW + 1,
        );
        assert_eq!((cache.releases.len(), &cache.etag), (2, &None));
        cache.record(Ok(Answer::Missing), NOW + 2);
        assert_eq!(
            (cache.releases.len(), cache.checked_at_ms),
            (0, Some(NOW + 2))
        );
    }

    #[test]
    fn skipping_suppresses_that_release_and_older_ones() {
        let current = Version::parse("0.1.0").unwrap();
        let mut cache = Cache {
            releases: releases(&["0.1.0", "0.1.2", "0.1.3"]),
            ..Cache::default()
        };
        assert_eq!(cache.offer(&current).unwrap().to_string(), "0.1.3");
        cache.skipped = Some("0.1.2".into());
        assert_eq!(cache.offer(&current).unwrap().to_string(), "0.1.3");
        cache.skipped = Some("0.1.3".into());
        assert_eq!(cache.offer(&current), None);
        // 0.1.3 was yanked: the older 0.1.2 stays suppressed.
        cache.releases = releases(&["0.1.0", "0.1.2"]);
        assert_eq!(cache.offer(&current), None);
        cache.releases = releases(&["0.1.0", "0.1.2", "0.1.4"]);
        assert_eq!(cache.offer(&current).unwrap().to_string(), "0.1.4");
        cache.skipped = Some("garbage".into());
        assert_eq!(cache.offer(&current).unwrap().to_string(), "0.1.4");
        assert!(cache.lists(&Version::parse("0.1.2").unwrap()));
        assert!(!cache.lists(&Version::parse("0.1.3").unwrap()));
    }

    #[test]
    fn a_merge_keeps_a_skip_written_in_between() {
        let (_temp, store) = bound();
        let stale = store.load();
        store
            .update(|cache| cache.skipped = Some("0.1.2".into()))
            .unwrap();
        // The background refresh read `stale` before the skip, and merges.
        assert!(stale.skipped.is_none());
        let merged = store
            .update(|cache| cache.record(Ok(Answer::Missing), NOW))
            .unwrap();
        assert_eq!(merged.skipped.as_deref(), Some("0.1.2"));
        assert_eq!(merged.checked_at_ms, Some(NOW));
    }

    #[test]
    fn a_new_build_removes_those_a_killed_install_left() {
        let (_temp, store) = bound();
        let directory = store.directory().unwrap().to_owned();
        let left = directory.join("build-kdheYg");
        fs::create_dir_all(left.join("target/release")).unwrap();
        fs::write(left.join("target/release/quip"), b"partial").unwrap();
        fs::write(directory.join("build-file"), b"not a build").unwrap();
        store
            .update(|cache| cache.skipped = Some("0.2.0".into()))
            .unwrap();
        let installing = store.try_install_lock().unwrap().unwrap();
        let build = store.build_directory(&installing).unwrap();
        assert!(!left.exists());
        assert_eq!(build.path().parent(), Some(directory.as_path()));
        let name = build.path().file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("build-"), "{name}");
        assert!(directory.join("build-file").exists());
        assert_eq!(store.load().skipped.as_deref(), Some("0.2.0"));
        // An update that ends normally removes its own.
        let path = build.path().to_owned();
        drop(build);
        assert!(!path.exists());
    }

    #[test]
    fn one_refresh_and_one_install_at_a_time() {
        let (_temp, store) = bound();
        let refresh = store.try_refresh_lock().unwrap().unwrap();
        assert!(store.try_refresh_lock().unwrap().is_none());
        let install = store.try_install_lock().unwrap().unwrap();
        assert!(store.try_install_lock().unwrap().is_none());
        // Writing the cache does not wait for either.
        store
            .update(|cache| cache.attempted_at_ms = Some(NOW))
            .unwrap();
        drop((refresh, install));
        assert!(store.try_refresh_lock().unwrap().is_some());
        assert!(store.try_install_lock().unwrap().is_some());
    }

    /// A process that another thread starts while a lock is held shares its
    /// open file description until the process execs. A duplicate descriptor
    /// stands in for that child's copy: dropping the lock releases it anyway.
    #[test]
    fn a_dropped_lock_is_free_while_a_starting_process_shares_its_file() {
        let (_temp, store) = bound();
        let refresh = store.try_refresh_lock().unwrap().unwrap();
        let install = store.try_install_lock().unwrap().unwrap();
        let shared = (
            refresh.0.try_clone().unwrap(),
            install._lock.0.try_clone().unwrap(),
        );
        drop((refresh, install));
        assert!(store.try_refresh_lock().unwrap().is_some());
        assert!(store.try_install_lock().unwrap().is_some());
        drop(shared);
    }
}
