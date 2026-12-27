//! Engine generation directories: removal of previous production
//! generations, and the directories of a capacity probe's engines.
//!
//! Each managed engine start creates `<lease dir>/generation-<id>`. Once the
//! new engine holds the lease and is healthy, no other generation in that
//! directory can belong to a running engine, so previous ones can go.
//!
//! A capacity probe takes the same lease and starts its engines in
//! `<lease dir>/probe-<run>/generation-<id>`, so a probe engine never runs
//! beside a production one. Pruning previous generations looks only at the
//! lease directory's own `generation-*` entries and never enters a probe
//! directory. A probe removes its directory when it ends; one that an
//! interrupted probe left, or that a probe failed to remove, goes at the next
//! probe or at the next production start, both of which hold the lease.

use std::{
    fs::{self, DirBuilder, File},
    io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

const PREFIX: &str = "generation-";
const PROBE_PREFIX: &str = "probe-";
const MAX_RUN_ID_BYTES: usize = 64;

/// How long taking an engine lease waits for a holder that has stopped to
/// let it go. A process the daemon starts while the lease is open, such as
/// a tool command as a probe ends, holds a copy of it until it executes its
/// program, and a router's model worker can exit a moment after the router.
pub(crate) const LEASE_SETTLE: Duration = Duration::from_secs(1);

/// How long taking a held engine lease waits before the next attempt.
const LEASE_RETRY: Duration = Duration::from_millis(10);

/// Take an engine lease with `take`, trying again for up to
/// [`LEASE_SETTLE`] while `held` says another process still holds it, as it
/// can just after production stops for a probe or a probe ends for
/// production. Only the attempt repeats: a lease is never unlocked before
/// it closes, since the engine it starts inherits it, and an engine that
/// still runs keeps it past the wait. Each attempt only tries the lock, and
/// the wait between attempts yields to the runtime, so the daemon's server
/// loop, which polls engine starts and probes directly, keeps answering
/// clients meanwhile.
pub(crate) async fn settled_lease<T, E>(
    mut take: impl FnMut() -> Result<T, E>,
    held: impl Fn(&E) -> bool,
) -> Result<T, E> {
    let deadline = tokio::time::Instant::now() + LEASE_SETTLE;
    loop {
        match take() {
            Err(error) if held(&error) && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(LEASE_RETRY).await;
            }
            result => return result,
        }
    }
}

/// [`settled_lease`] for a synchronous test, blocking its thread between
/// attempts.
#[cfg(test)]
pub(crate) fn settled_lease_blocking<T, E>(
    mut take: impl FnMut() -> Result<T, E>,
    held: impl Fn(&E) -> bool,
) -> Result<T, E> {
    let deadline = std::time::Instant::now() + LEASE_SETTLE;
    loop {
        match take() {
            Err(error) if held(&error) && std::time::Instant::now() < deadline => {
                std::thread::sleep(LEASE_RETRY);
            }
            result => return result,
        }
    }
}

/// The generation directories of one capacity probe's engines,
/// `<lease dir>/probe-<run>`, which exist only while the probe holds the
/// engine lease of that lease directory.
///
/// Each probe engine stages its own generation inside and inherits a clone of
/// the lease, as a production engine does. [`Self::finish`] removes the
/// directory and then releases the lease; dropping the value does the same
/// on a best-effort basis, so a cancelled or failed probe leaves nothing
/// behind. Stop every probe engine first: an engine that still runs holds
/// the lease and its files.
///
/// The lease keeps production out, not a second probe engine, so the probe
/// runs one engine at a time: each takes the probe's [`ProbeEngineClaim`]
/// and holds it until it has stopped.
#[derive(Debug)]
pub struct ProbeGenerations {
    directory: PathBuf,
    lease: Option<File>,
    /// Set while a claim on the probe's engine is held.
    engine: Arc<AtomicBool>,
}

/// One probe engine's claim on its probe. While it is held the probe starts
/// no other engine, which would load a second model beside the first under
/// the same lease. The engine keeps it until its processes have exited;
/// dropping it lets the next engine start.
#[derive(Debug)]
pub struct ProbeEngineClaim(Arc<AtomicBool>);

impl Drop for ProbeEngineClaim {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl ProbeGenerations {
    /// Create `probe-<run>` in `lease_directory`, whose engine lease `lease`
    /// holds. Probe directories that an interrupted probe left are removed
    /// first: with the lease held, no engine can still be using them.
    pub fn create(lease_directory: &Path, lease: File, run: &str) -> io::Result<Self> {
        if run.is_empty()
            || run.len() > MAX_RUN_ID_BYTES
            || !run
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a probe run ID must be 1 to 64 ASCII letters, digits, hyphens or underscores",
            ));
        }
        if let Some((path, error)) = remove_probe_directories(lease_directory).pop() {
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "could not remove the earlier probe directory {}: {error}",
                    path.display()
                ),
            ));
        }
        let directory = lease_directory.join(format!("{PROBE_PREFIX}{run}"));
        DirBuilder::new().mode(0o700).create(&directory)?;
        File::open(lease_directory)?.sync_all()?;
        Ok(Self {
            directory,
            lease: Some(lease),
            engine: Arc::default(),
        })
    }

    /// The probe's directory.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// A path for the next probe engine's generation, which does not exist
    /// yet.
    pub fn next_generation(&self) -> PathBuf {
        self.directory
            .join(format!("{PREFIX}{}", quip_types::CommandId::new()))
    }

    /// Claim the probe's engine for the next probe engine. Refused while an
    /// earlier engine of this probe holds its claim, which it does until it
    /// has stopped.
    pub fn claim_engine(&self) -> io::Result<ProbeEngineClaim> {
        if self.engine.swap(true, Ordering::AcqRel) {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "an earlier engine of this capacity probe has not stopped",
            ));
        }
        Ok(ProbeEngineClaim(self.engine.clone()))
    }

    /// A descriptor of the engine lease for a probe engine to inherit, so the
    /// lease stays held while the engine runs even if Quip exits.
    pub fn lease(&self) -> io::Result<File> {
        self.lease
            .as_ref()
            .expect("the lease is held until the probe directory is gone")
            .try_clone()
    }

    /// Remove the probe's directory, then release the engine lease.
    pub fn finish(mut self) -> io::Result<()> {
        let removed = self.remove();
        // The lease outlives the removal even when it failed. The next probe
        // or production start removes what is left under the same lease.
        drop(self.lease.take());
        removed
    }

    fn remove(&self) -> io::Result<()> {
        match fs::remove_dir_all(&self.directory) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

impl Drop for ProbeGenerations {
    fn drop(&mut self) {
        // An interrupted stop can drop this owner before its engine.
        // Recovery, under the next lease, must clean up in that case.
        if self.lease.is_some()
            && !self.engine.load(Ordering::Acquire)
            && let Err(error) = self.remove()
        {
            eprintln!(
                "quip: could not remove the probe directory {}: {error}",
                self.directory.display()
            );
        }
    }
}

/// Remove the probe directories in `parent`, an engine lease directory, that
/// an interrupted probe left or a probe failed to remove: they can hold a
/// probe's SSD cache. Call only while the new production engine holds the
/// lease, so no probe can be running. A failure is written to the service
/// log and never fails the start.
pub(crate) fn remove_leftover_probes(parent: &Path, engine: &str) {
    for (path, error) in remove_probe_directories(parent) {
        eprintln!(
            "quip: could not remove the {engine} probe directory {}: {error}",
            path.display()
        );
    }
}

/// Remove every real `probe-*` directory in `parent`, without following
/// symlinks. Returns the paths that could not be removed.
fn remove_probe_directories(parent: &Path) -> Vec<(PathBuf, io::Error)> {
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) => return vec![(parent.to_owned(), error)],
    };
    let mut failures = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                failures.push((parent.to_owned(), error));
                continue;
            }
        };
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(PROBE_PREFIX))
        {
            continue;
        }
        match entry.metadata() {
            Ok(meta) if meta.is_dir() => {
                if let Err(error) = fs::remove_dir_all(entry.path()) {
                    failures.push((entry.path(), error));
                }
            }
            Ok(_) => {}
            Err(error) => failures.push((entry.path(), error)),
        }
    }
    failures
}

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

/// Exclude every router in a generation by identity, independent of modification order.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) fn prune_others(parent: &Path, active: &[PathBuf]) {
    let Some(first) = active.first() else { return };
    for (path, error) in prune_with(parent, first, 0, |path| {
        if active.iter().any(|dir| dir == path) {
            Ok(())
        } else {
            fs::remove_dir_all(path)
        }
    }) {
        eprintln!(
            "quip: could not remove previous llama.cpp generation {}: {error}",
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
pub(super) mod survivor;

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::FileTimes,
        os::unix::fs::{PermissionsExt, symlink},
        time::Instant,
    };

    /// A lease a stopped holder lets go within the wait is taken; one held
    /// past it is refused once the wait ends. The holder here is a task on
    /// the same single-threaded runtime, so it lets go only because the
    /// wait yields: a wait that blocked the thread would be refused.
    #[tokio::test]
    async fn a_lease_is_taken_once_its_last_holder_lets_it_go() {
        use fs2::FileExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("engine.lock");
        let lease = || {
            let file = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)?;
            file.try_lock_exclusive().map(|()| file)
        };
        let busy = |error: &io::Error| error.kind() == io::ErrorKind::WouldBlock;

        let holder = lease().unwrap();
        let release = async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(holder);
        };
        let started = Instant::now();
        let (taken, ()) = tokio::join!(settled_lease(lease, busy), release);
        let taken = taken.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(90));

        let started = Instant::now();
        let refused = settled_lease(lease, busy).await.unwrap_err();
        assert!(busy(&refused));
        assert!(started.elapsed() >= LEASE_SETTLE);
        // The blocking variant for synchronous tests follows the same rule.
        let refused = settled_lease_blocking(lease, busy).unwrap_err();
        assert!(busy(&refused));
        drop(taken);
        settled_lease_blocking(lease, busy).unwrap();
    }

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

    /// The engine lease of `parent`, taken as the managed engines take it.
    fn take_lease(parent: &Path) -> io::Result<File> {
        use fs2::FileExt;
        let lease = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(parent.join("engine.lock"))?;
        lease.try_lock_exclusive()?;
        Ok(lease)
    }

    /// [`take_lease`] after this test dropped a holder of the lease. A
    /// parallel test may fork while that descriptor is open, and such a
    /// child holds the lease until it execs, so the lease is retried for up
    /// to a second.
    fn retake_lease(parent: &Path) -> File {
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            match take_lease(parent) {
                Ok(lease) => return lease,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("could not take the engine lease again: {error}"),
            }
        }
    }

    fn private(path: &Path) -> PathBuf {
        DirBuilder::new().mode(0o700).create(path).unwrap();
        path.to_owned()
    }

    #[test]
    fn probe_generations_live_under_the_lease_and_go_when_the_probe_ends() {
        let root = tempfile::tempdir().unwrap();
        let parent = private(&root.path().join("managed omlx"));
        let production = generation(&parent, "generation-production", 60);
        let probe =
            ProbeGenerations::create(&parent, take_lease(&parent).unwrap(), "run-1").unwrap();
        assert_eq!(probe.directory(), parent.join("probe-run-1"));
        assert_eq!(
            probe.directory().metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        let first = probe.next_generation();
        let second = probe.next_generation();
        assert_ne!(first, second);
        assert_eq!(first.parent(), Some(probe.directory()));
        assert!(
            first
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("generation-")
        );
        assert!(!first.exists());
        fs::create_dir(&first).unwrap();
        fs::write(first.join("settings.json"), b"{}").unwrap();

        // A production start finds the lease held, and production pruning
        // never enters the probe's directory.
        assert_eq!(
            take_lease(&parent).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let next_production = generation(&parent, "generation-next", 0);
        assert!(
            prune_with(&parent, &next_production, 0, |path| fs::remove_dir_all(
                path
            ))
            .is_empty()
        );
        assert!(!production.exists());
        assert!(first.join("settings.json").exists());

        // An engine inherits a descriptor of the same lease.
        let inherited = probe.lease().unwrap();
        probe.finish().unwrap();
        assert!(!parent.join("probe-run-1").exists());
        assert_eq!(
            take_lease(&parent).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(inherited);
        drop(retake_lease(&parent));
        assert!(next_production.exists());
    }

    #[test]
    fn a_new_probe_removes_what_an_interrupted_one_left_and_a_dropped_one_cleans_up() {
        let root = tempfile::tempdir().unwrap();
        let parent = private(&root.path().join("managed-llama"));
        let weights = private(&root.path().join("weights"));
        fs::write(weights.join("model.gguf"), b"weights").unwrap();
        let stale = private(&parent.join("probe-crashed"));
        let stale_generation = generation(&stale, "generation-old", 0);
        symlink(&weights, stale_generation.join("weights")).unwrap();
        symlink(&weights, parent.join("probe-link")).unwrap();
        fs::write(parent.join("probe-file"), b"not a directory").unwrap();
        let current = generation(&parent, "generation-current", 0);

        let lease = take_lease(&parent).unwrap();
        let probe = ProbeGenerations::create(&parent, lease, "next").unwrap();
        assert!(!stale.exists());
        assert!(weights.join("model.gguf").exists());
        assert!(fs::symlink_metadata(parent.join("probe-link")).is_ok());
        assert!(parent.join("probe-file").exists());
        assert!(current.exists());

        let directory = probe.directory().to_owned();
        fs::create_dir(probe.next_generation()).unwrap();
        drop(probe);
        assert!(!directory.exists());
        drop(retake_lease(&parent));
    }

    #[test]
    fn an_interrupted_probe_keeps_its_directory_until_recovery() {
        let root = tempfile::tempdir().unwrap();
        let parent = private(&root.path().join("managed-llama"));
        let probe =
            ProbeGenerations::create(&parent, take_lease(&parent).unwrap(), "first").unwrap();
        let claim = probe.claim_engine().unwrap();
        let directory = probe.directory().to_owned();
        drop(probe);
        assert!(directory.is_dir());
        drop(claim);
        let next = ProbeGenerations::create(&parent, retake_lease(&parent), "second").unwrap();
        assert!(!directory.exists());
        next.finish().unwrap();
    }

    /// A probe runs one engine at a time: a second claim is refused until the
    /// first engine gives its claim back.
    #[test]
    fn a_probe_claims_its_engine_for_one_engine_at_a_time() {
        let root = tempfile::tempdir().unwrap();
        let parent = private(&root.path().join("managed-llama"));
        let probe = ProbeGenerations::create(&parent, take_lease(&parent).unwrap(), "one").unwrap();
        let first = probe.claim_engine().unwrap();
        assert_eq!(
            probe.claim_engine().unwrap_err().kind(),
            io::ErrorKind::ResourceBusy
        );
        drop(first);
        let second = probe.claim_engine().unwrap();
        assert!(probe.claim_engine().is_err());
        drop(second);
        probe.finish().unwrap();
    }

    /// A production start removes probe directories left behind, and only
    /// those, without following their links.
    #[test]
    fn a_production_start_removes_leftover_probe_directories() {
        let root = tempfile::tempdir().unwrap();
        let parent = private(&root.path().join("managed-omlx"));
        let weights = private(&root.path().join("weights"));
        fs::write(weights.join("model.gguf"), b"weights").unwrap();
        let stale = private(&parent.join("probe-crashed"));
        let stale_generation = generation(&stale, "generation-old", 0);
        symlink(&weights, stale_generation.join("weights")).unwrap();
        fs::create_dir(stale_generation.join("ssd-cache")).unwrap();
        symlink(&weights, parent.join("probe-link")).unwrap();
        let current = generation(&parent, "generation-current", 0);

        remove_leftover_probes(&parent, "oMLX");
        assert!(!stale.exists());
        assert!(fs::symlink_metadata(parent.join("probe-link")).is_ok());
        assert!(current.join("models.ini").exists());
        assert!(weights.join("model.gguf").exists());
        // Nothing to remove, or an unreadable directory, never fails.
        remove_leftover_probes(&parent, "oMLX");
        remove_leftover_probes(&root.path().join("missing"), "llama.cpp");
    }

    #[test]
    fn probe_run_ids_must_be_plain_names() {
        let root = tempfile::tempdir().unwrap();
        let parent = private(&root.path().join("state"));
        for run in ["", "../escape", "a/b", "run id", &"x".repeat(65)] {
            let error = ProbeGenerations::create(&parent, retake_lease(&parent), run).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{run:?}");
        }
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);
    }
}
