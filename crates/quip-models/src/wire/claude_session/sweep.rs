//! The start-up sweep (CT §14.2): what a daemon that ended without
//! cleaning up left under `run/`, its children and its step directories.
//!
//! An instance is gone when its lock file can be locked, or when its
//! directory has no lock file. For each of its step directories, the sweep
//! reads `pid`, and kills the child's process group when a process with that
//! id still runs and started when the record says, so a reused process id is
//! never signalled. Then it removes the directories, the instance's and
//! finally its lock file. A live instance, this process's own included, is
//! never touched.
//!
//! Claude Code doesn't exit on stdin EOF while its request is in flight: it
//! finishes the request, then exits (CT §8.3). After a crash, a child
//! therefore lives on until its request ends, or until this sweep.
//!
//! The sweep also keeps the newest two files in the isolated profile's
//! `config/backups/` (CT §14.3).

use super::{
    process::{PidRecord, start_identity},
    step::{CONFIG_DIR, LOCK_SUFFIX, LOCK_TEMPORARY_SUFFIX, PID_FILE, RUN_DIR},
};
use rustix::process::{Pid, Signal, kill_process_group};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

/// The largest `pid` file read.
const MAX_PID_FILE: u64 = 4096;

/// How long a killed group is given to go before its directory is removed.
const GROUP_WAIT: Duration = Duration::from_secs(2);

/// How many of Claude Code's own `.claude.json` backups the isolated
/// profile keeps.
pub const KEPT_BACKUPS: usize = 2;

/// What a sweep did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Instances of ended daemons removed.
    pub instances: usize,
    /// Their step directories removed.
    pub steps: usize,
    /// Process groups killed: leftover children still running.
    pub killed: usize,
    /// Directories or files that could not be removed; the next sweep tries
    /// again.
    pub failed: usize,
    /// Backups removed from the isolated profile's config dir.
    pub backups: usize,
}

/// Whether `root` holds anything an ended daemon left: an instance whose
/// lock can be taken, or a directory without one.
pub fn has_leftovers(root: &Path) -> bool {
    leftovers(&root.join(RUN_DIR)).next().is_some()
}

/// Sweeps `root` (`$QUIP_STATE/claude-session`). Best effort: errors only
/// count in the report.
pub fn sweep(root: &Path) -> SweepReport {
    let mut report = SweepReport::default();
    let run = root.join(RUN_DIR);
    for leftover in leftovers(&run).collect::<Vec<_>>() {
        match leftover {
            Leftover::Instance { dir, lock } => {
                sweep_instance(&dir, &mut report);
                if dir.exists() {
                    report.failed += 1;
                    continue;
                }
                report.instances += 1;
                if let Some((path, _lock)) = lock
                    && fs::remove_file(&path).is_err()
                {
                    report.failed += 1;
                }
            }
            Leftover::Lock { path, _lock } => {
                if fs::remove_file(&path).is_err() {
                    report.failed += 1;
                }
            }
        }
    }
    report.backups = prune_backups(&root.join(CONFIG_DIR).join("backups"));
    report
}

/// Something under `run/` whose daemon is gone. A held lock is kept until
/// the leftover is removed.
enum Leftover {
    /// An instance directory, with its lock when it has a lock file.
    Instance {
        dir: PathBuf,
        lock: Option<(PathBuf, fs::File)>,
    },
    /// A lock file without a directory: one being renamed into place when
    /// its daemon died, or whose directory a sweep already removed.
    Lock { path: PathBuf, _lock: fs::File },
}

/// Locks `path` when no live daemon holds it.
fn take_lock(path: &Path) -> Option<fs::File> {
    let file = fs::OpenOptions::new().write(true).open(path).ok()?;
    fs2::FileExt::try_lock_exclusive(&file).ok()?;
    Some(file)
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
}

fn leftovers(run: &Path) -> impl Iterator<Item = Leftover> {
    let entries: Vec<(String, PathBuf)> = fs::read_dir(run)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.path())))
        .collect();
    entries.into_iter().filter_map(move |(name, path)| {
        if let Some(id) = name
            .strip_suffix(LOCK_SUFFIX)
            .filter(|id| !id.starts_with('.'))
        {
            let lock = take_lock(&path)?;
            let dir = run.join(id);
            return Some(if is_real_dir(&dir) {
                Leftover::Instance {
                    dir,
                    lock: Some((path, lock)),
                }
            } else {
                Leftover::Lock { path, _lock: lock }
            });
        }
        if name.starts_with('.') && name.ends_with(LOCK_TEMPORARY_SUFFIX) {
            let lock = take_lock(&path)?;
            return Some(Leftover::Lock { path, _lock: lock });
        }
        // Looked up now, not in the listing: a daemon puts its lock file in
        // place before it creates its directory, so a directory seen here
        // has its lock file by now unless its daemon is gone.
        let has_lock = fs::symlink_metadata(run.join(format!("{name}{LOCK_SUFFIX}"))).is_ok();
        (!has_lock && !name.starts_with('.') && is_real_dir(&path)).then_some(Leftover::Instance {
            dir: path,
            lock: None,
        })
    })
}

fn sweep_instance(dir: &Path, report: &mut SweepReport) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if is_real_dir(&path) {
            if kill_leftover_child(&path.join(PID_FILE)) {
                report.killed += 1;
            }
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(super::step::STEP_PREFIX))
            {
                report.steps += 1;
            }
        }
        let removed = if is_real_dir(&path) {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        if removed.is_err() {
            report.failed += 1;
        }
    }
    let _ = fs::remove_dir(dir);
}

/// Kills the process group a step's `pid` names when its leader still runs
/// and started when the record says. Returns whether it signalled.
fn kill_leftover_child(pid_file: &Path) -> bool {
    let Some(record) = read_pid(pid_file) else {
        return false;
    };
    let Some(recorded) = record.start.as_deref() else {
        return false;
    };
    if start_identity(record.pid).as_deref() != Some(recorded) {
        return false;
    }
    let Some(group) = i32::try_from(record.pgid).ok().and_then(Pid::from_raw) else {
        return false;
    };
    if kill_process_group(group, Signal::KILL).is_err() {
        return false;
    }
    // The group was signalled; give it a moment to go, so nothing is still
    // writing in the directory removed next. Its leader isn't this
    // process's child: whoever adopted it reaps it.
    let deadline = Instant::now() + GROUP_WAIT;
    while rustix::process::test_kill_process_group(group).is_ok() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

fn read_pid(path: &Path) -> Option<PidRecord> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_PID_FILE)
        .read_to_end(&mut bytes)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Keeps the newest [`KEPT_BACKUPS`] regular files in `backups`. Returns
/// how many it removed.
fn prune_backups(backups: &Path) -> usize {
    let mut files: Vec<(SystemTime, PathBuf)> = fs::read_dir(backups)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let metadata = fs::symlink_metadata(entry.path()).ok()?;
            metadata
                .file_type()
                .is_file()
                .then(|| Some((metadata.modified().ok()?, entry.path())))
                .flatten()
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    files
        .into_iter()
        .skip(KEPT_BACKUPS)
        .filter(|(_, path)| fs::remove_file(path).is_ok())
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::claude_session::step::{ClaudeSessionHost, STATE_DIR};
    use std::os::unix::fs::DirBuilderExt;

    fn layout() -> (tempfile::TempDir, PathBuf) {
        let state = tempfile::tempdir().unwrap();
        let root = state.path().join(STATE_DIR);
        (state, root)
    }

    #[test]
    fn a_live_instance_is_never_swept() {
        let (_state, root) = layout();
        let (host, _) = ClaudeSessionHost::open(&root).unwrap();
        let step = host.step().unwrap();
        step.write_system("x").unwrap();
        assert!(!has_leftovers(&root));
        let report = sweep(&root);
        assert_eq!(report, SweepReport::default());
        assert!(step.system_file().exists());
        let (other, _) = ClaudeSessionHost::open(&root).unwrap();
        assert!(step.system_file().exists(), "a second daemon's sweep too");
        drop(other);
    }

    #[test]
    fn leftover_directories_and_locks_are_removed() {
        let (_state, root) = layout();
        let (host, _) = ClaudeSessionHost::open(&root).unwrap();
        let run = root.join(RUN_DIR);
        // A directory with no lock file: its daemon is gone.
        let orphan = run.join("0190aaaa");
        fs::DirBuilder::new().mode(0o700).create(&orphan).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(orphan.join("step-1"))
            .unwrap();
        fs::write(orphan.join("step-1/system.txt"), b"x").unwrap();
        fs::write(orphan.join("step-1/pid"), b"not json").unwrap();
        // An unlocked lock file and its directory.
        let dead = run.join("0190bbbb");
        fs::create_dir(&dead).unwrap();
        fs::create_dir(dead.join("calibration-1")).unwrap();
        fs::write(run.join(format!("0190bbbb{LOCK_SUFFIX}")), b"").unwrap();
        // A lock file still under its temporary name, and one alone.
        fs::write(run.join(format!(".0190cccc{LOCK_TEMPORARY_SUFFIX}")), b"").unwrap();
        fs::write(run.join(format!("0190dddd{LOCK_SUFFIX}")), b"").unwrap();
        // Not a directory of ours: a symlink is never followed.
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("keep"), b"x").unwrap();
        std::os::unix::fs::symlink(outside.path(), run.join("0190eeee")).unwrap();

        assert!(has_leftovers(&root));
        let report = sweep(&root);
        assert_eq!(report.instances, 2);
        assert_eq!(report.steps, 1);
        assert_eq!(report.killed, 0);
        assert_eq!(report.failed, 0);
        let mut left: Vec<String> = fs::read_dir(&run)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let own = host.instance_dir().file_name().unwrap().to_str().unwrap();
        let mut expected = vec![
            own.to_owned(),
            format!("{own}{LOCK_SUFFIX}"),
            "0190eeee".to_owned(),
        ];
        expected.sort();
        assert_eq!(left, expected);
        assert!(outside.path().join("keep").exists());
        assert!(!has_leftovers(&root));
    }

    #[test]
    fn the_isolated_profile_keeps_its_two_newest_backups() {
        let (_state, root) = layout();
        let backups = root.join(CONFIG_DIR).join("backups");
        fs::create_dir_all(&backups).unwrap();
        let now = SystemTime::now();
        for age in 0..5u64 {
            let path = backups.join(format!(".claude.json.backup.{age}"));
            fs::write(&path, b"{}").unwrap();
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(now - std::time::Duration::from_secs(age * 60))
                .unwrap();
        }
        let report = sweep(&root);
        assert_eq!(report.backups, 3);
        let mut left: Vec<String> = fs::read_dir(&backups)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, [".claude.json.backup.0", ".claude.json.backup.1"]);
    }
}
