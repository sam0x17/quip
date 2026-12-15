//! Local build times are disposable. Never wait for a cache lock or create
//! state directories on behalf of an update.
use quip_runtime::RuntimePaths;
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
use std::{
    fs::File,
    io::Read,
    os::unix::fs::{FileExt, MetadataExt},
    path::Component,
    time::Duration,
};

const DEFAULT: Duration = Duration::from_secs(600);
const MAX_BUILD: Duration = Duration::from_secs(24 * 60 * 60);
const SAMPLES: usize = 8;
const MAX_BYTES: u64 = 512;

#[derive(Clone, Copy)]
pub(crate) enum BuildKind {
    Source,
    Release,
}

impl BuildKind {
    fn name(self) -> &'static str {
        match self {
            Self::Source => "update-source-times.json",
            Self::Release => "update-release-times.json",
        }
    }
}

pub(crate) fn estimate(paths: &RuntimePaths, kind: BuildKind) -> Duration {
    let Some((_, times)) = history(paths, kind, false) else {
        return DEFAULT;
    };
    times
        .iter()
        .sum::<Duration>()
        .checked_div(times.len() as u32)
        .unwrap_or(DEFAULT)
}

pub(crate) fn remember(paths: &RuntimePaths, kind: BuildKind, elapsed: Duration) {
    if elapsed.is_zero() || elapsed > MAX_BUILD {
        return;
    }
    let Some((file, mut times)) = history(paths, kind, true) else {
        return;
    };
    if times.len() == SAMPLES {
        times.remove(0);
    }
    times.push(elapsed);
    // Stay on the verified descriptor. An interrupted write can at worst
    // lose an estimate, and the next successful build replaces bad data.
    if let Ok(bytes) = serde_json::to_vec(&times) {
        let _ = file
            .0
            .write_all_at(&bytes, 0)
            .and_then(|()| file.0.set_len(bytes.len() as u64));
    }
}

// A concurrently spawned child can inherit the locked descriptor until
// exec. Release the lock explicitly even when another descriptor survives.
struct Locked(File);

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn history(paths: &RuntimePaths, kind: BuildKind, write: bool) -> Option<(Locked, Vec<Duration>)> {
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mut dir = File::open("/").ok()?;
    for component in paths.state.strip_prefix("/").ok()?.components() {
        let Component::Normal(name) = component else {
            return None;
        };
        dir = fs::openat(
            &dir,
            name,
            flags | OFlags::DIRECTORY | OFlags::RDONLY,
            Mode::empty(),
        )
        .ok()?
        .into();
    }
    let uid = rustix::process::geteuid().as_raw();
    let meta = dir.metadata().ok()?;
    if meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return None;
    }
    let name = kind.name();
    let access = match fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {
            if write {
                OFlags::RDWR
            } else {
                OFlags::RDONLY
            }
        }
        Err(rustix::io::Errno::NOENT) if write => OFlags::RDWR | OFlags::CREATE | OFlags::EXCL,
        _ => return None,
    };
    let file = File::from(fs::openat(&dir, name, flags | access, Mode::from_raw_mode(0o600)).ok()?);
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != uid
        || meta.nlink() != 1
        || meta.mode() & 0o7777 != 0o600
        || meta.len() > MAX_BYTES
    {
        return None;
    }
    if write {
        file.try_lock().ok()?;
    } else {
        file.try_lock_shared().ok()?;
    }
    let file = Locked(file);
    let mut bytes = Vec::new();
    (&file.0).take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let times = serde_json::from_slice::<Vec<Duration>>(&bytes)
        .ok()
        .filter(|times| {
            times.len() <= SAMPLES && times.iter().all(|t| !t.is_zero() && *t <= MAX_BUILD)
        })
        .unwrap_or_default();
    Some((file, times))
}

#[cfg(test)]
mod tests {
    use super::{BuildKind::*, *};
    use std::{
        fs::{self, Permissions},
        os::unix::fs::{FileTypeExt, PermissionsExt, symlink},
    };

    fn private() -> (tempfile::TempDir, RuntimePaths) {
        let root = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let paths = RuntimePaths::new(root.path(), root.path().join("config")).unwrap();
        (root, paths)
    }

    #[test]
    fn inherited_descriptors_do_not_hold_the_timer_lock() {
        let (_root, paths) = private();
        let (locked, _) = history(&paths, Source, true).unwrap();
        let _inherited = locked.0.try_clone().unwrap();
        drop(locked);
        let elapsed = Duration::from_secs(22);
        remember(&paths, Source, elapsed);
        assert_eq!(estimate(&paths, Source), elapsed);
    }

    #[test]
    fn each_build_kind_uses_its_last_eight_successes() {
        let (_root, paths) = private();
        assert_eq!(estimate(&paths, Source), Duration::from_secs(600));
        assert!(!paths.state.join(Source.name()).exists());
        remember(&paths, Source, Duration::from_secs(100));
        for seconds in 1..=8 {
            remember(&paths, Source, Duration::from_secs(seconds));
        }
        assert_eq!(estimate(&paths, Source), Duration::from_millis(4500));
        assert_eq!(estimate(&paths, Release), DEFAULT);
        remember(&paths, Release, Duration::from_millis(1501));
        remember(&paths, Release, Duration::ZERO);
        remember(&paths, Release, Duration::MAX);
        assert_eq!(estimate(&paths, Release), Duration::from_millis(1501));
        assert_eq!(estimate(&paths, Source), Duration::from_millis(4500));
        assert_eq!(
            fs::metadata(paths.state.join(Source.name()))
                .unwrap()
                .mode()
                & 0o777,
            0o600
        );
        assert!(!paths.config.exists());
    }

    #[test]
    fn corrupt_samples_reset_and_locked_or_oversize_files_are_left_alone() {
        let (_root, paths) = private();
        let path = paths.state.join(Source.name());
        let sample = Duration::from_secs(30);
        remember(&paths, Source, sample);
        for bytes in [
            b"incomplete".to_vec(),
            serde_json::to_vec(&[sample; SAMPLES + 1]).unwrap(),
            serde_json::to_vec(&[Duration::ZERO]).unwrap(),
            serde_json::to_vec(&[Duration::MAX]).unwrap(),
        ] {
            fs::write(&path, bytes).unwrap();
            assert_eq!(estimate(&paths, Source), DEFAULT);
            remember(&paths, Source, sample);
            assert_eq!(estimate(&paths, Source), sample);
        }
        let held = File::options().read(true).write(true).open(&path).unwrap();
        held.try_lock().unwrap();
        assert_eq!(estimate(&paths, Source), DEFAULT);
        remember(&paths, Source, DEFAULT);
        held.unlock().unwrap();
        drop(held);
        assert_eq!(estimate(&paths, Source), sample);
        let large = vec![0; MAX_BYTES as usize + 1];
        fs::write(&path, &large).unwrap();
        remember(&paths, Source, sample);
        assert_eq!(fs::read(&path).unwrap(), large);
    }

    #[test]
    fn unsafe_paths_and_pipes_are_skipped() {
        let (_root, mut paths) = private();
        let target = paths.state.join(Release.name());
        let path = paths.state.join(Source.name());
        remember(&paths, Release, Duration::from_secs(17));
        let original = fs::read(&target).unwrap();
        for symbolic in [true, false] {
            if symbolic {
                symlink(&target, &path).unwrap();
            } else {
                fs::hard_link(&target, &path).unwrap();
            }
            assert_eq!(estimate(&paths, Source), DEFAULT);
            remember(&paths, Source, DEFAULT);
            assert_eq!(fs::read(&target).unwrap(), original);
            fs::remove_file(&path).unwrap();
        }
        assert!(
            std::process::Command::new("/usr/bin/mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(estimate(&paths, Source), DEFAULT);
        remember(&paths, Source, DEFAULT);
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_fifo());
        for mode in [0o644, 0o000] {
            fs::set_permissions(&target, Permissions::from_mode(mode)).unwrap();
            assert_eq!(estimate(&paths, Release), DEFAULT);
            remember(&paths, Release, DEFAULT);
            fs::set_permissions(&target, Permissions::from_mode(0o600)).unwrap();
            assert_eq!(fs::read(&target).unwrap(), original);
        }
        paths.state.push("missing");
        remember(&paths, Source, DEFAULT);
        assert!(!paths.state.exists());
    }
}
