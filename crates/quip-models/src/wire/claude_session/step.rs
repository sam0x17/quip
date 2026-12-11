//! The transport's directories under Quip's state (CT §5.1, §14): the
//! neutral working directory, the isolated profile's config dir, and one
//! owner-only directory per step, removed when the step ends.
//!
//! ```text
//! $QUIP_STATE/claude-session/            0700
//!   cwd/                                 0700  the neutral cwd, empty, shared
//!   config/                              0700  the isolated profile's config dir
//!   run/                                 0700
//!     <instance>.lock                    0600  locked while its daemon lives
//!     <instance>/                        0700  one per running daemon
//!       step-<uuidv7>/                   0700  one per step
//!         s/<session id>.jsonl           0600  the session
//!         system.txt                     0600  Quip's system prompt
//!         overlay.json                   0600  the settings overlay
//!         cc-tmp/                        0700  CLAUDE_CODE_TMPDIR
//!         debug.log                            only with audit = "debug-log"
//!         pid                            0600  the child, for the sweep
//!       calibration-<uuidv7>/            0700  a calibration's HOME and config
//! ```
//!
//! Each daemon instance holds an exclusive advisory lock on its
//! `<instance>.lock` for as long as it lives, and the kernel drops it when
//! the process dies. The lock file is locked under a temporary name and then
//! renamed into place, and it is created before the instance's directory and
//! removed after it, so a directory whose lock can be taken, or which has no
//! lock file, belongs to a daemon that is gone ([`super::sweep`]).

use super::sweep::{self, SweepReport};
use quip_external_session::{claude::write::RenderedSession, fs::create_new};
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};
use uuid::Uuid;

/// The transport's directory under Quip's state directory.
pub const STATE_DIR: &str = "claude-session";
/// The running daemons' step directories, under [`STATE_DIR`].
pub const RUN_DIR: &str = "run";
/// The neutral working directory, under [`STATE_DIR`].
pub const CWD_DIR: &str = "cwd";
/// The isolated profile's `CLAUDE_CONFIG_DIR`, under [`STATE_DIR`].
pub const CONFIG_DIR: &str = "config";
/// The start of a step directory's name.
pub const STEP_PREFIX: &str = "step-";
/// The start of a calibration directory's name.
pub const CALIBRATION_PREFIX: &str = "calibration-";
/// The suffix of an instance's lock file.
pub const LOCK_SUFFIX: &str = ".lock";
/// A lock file before it is renamed into place.
pub(crate) const LOCK_TEMPORARY_SUFFIX: &str = ".lock.tmp";

/// The file in a step directory that names its child.
pub const PID_FILE: &str = "pid";
/// The session's directory in a step directory.
pub const SESSION_DIR: &str = "s";
pub const SYSTEM_FILE: &str = "system.txt";
pub const OVERLAY_FILE: &str = "overlay.json";
pub const CC_TMP_DIR: &str = "cc-tmp";
pub const DEBUG_FILE: &str = "debug.log";

/// Creates `path` owner-only, or makes an existing directory owner-only.
/// Refuses a symbolic link or anything that isn't a directory.
pub(crate) fn private_dir(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path)?;
            if !metadata.file_type().is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "not a directory",
                ));
            }
            if metadata.permissions().mode() & 0o077 != 0 {
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
        }
        Err(error) => return Err(error),
    }
    Ok(())
}

/// The transport's directories, and this daemon's instance under `run/`.
/// Clones share the instance.
#[derive(Clone, Debug)]
pub struct ClaudeSessionHost {
    root: PathBuf,
    cwd: PathBuf,
    config: PathBuf,
    instance: Arc<Instance>,
}

/// One daemon's directory under `run/`, and the lock it holds. Removed,
/// with the lock file after it, when the last step and the host are gone.
#[derive(Debug)]
pub(crate) struct Instance {
    dir: PathBuf,
    lock_path: PathBuf,
    /// Held, never read: the lock lives as long as the file is open.
    _lock: fs::File,
}

impl Instance {
    /// Takes a new instance under `run`. A daemon starting at the same
    /// moment can sweep a lock file still under its temporary name, so a
    /// failed attempt is retried with a new name.
    fn create(run: &Path) -> io::Result<Self> {
        let mut attempt = 0;
        loop {
            match Self::try_create(run) {
                Err(error) if attempt < 3 && error.kind() != io::ErrorKind::PermissionDenied => {
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    fn try_create(run: &Path) -> io::Result<Self> {
        let id = Uuid::now_v7().simple().to_string();
        let temporary = run.join(format!(".{id}{LOCK_TEMPORARY_SUFFIX}"));
        let lock_path = run.join(format!("{id}{LOCK_SUFFIX}"));
        let locked = (|| -> io::Result<fs::File> {
            let lock = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            fs2::FileExt::try_lock_exclusive(&lock)?;
            fs::rename(&temporary, &lock_path)?;
            Ok(lock)
        })();
        let lock = locked.inspect_err(|_| {
            let _ = fs::remove_file(&temporary);
        })?;
        let dir = run.join(&id);
        if let Err(error) = fs::DirBuilder::new().mode(0o700).create(&dir) {
            let _ = fs::remove_file(&lock_path);
            return Err(error);
        }
        Ok(Self {
            dir,
            lock_path,
            _lock: lock,
        })
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        // The directory first, then the lock file: a directory without a
        // lock file is a leftover the next sweep removes.
        if fs::remove_dir_all(&self.dir).is_ok() || !self.dir.exists() {
            let _ = fs::remove_file(&self.lock_path);
        }
    }
}

impl ClaudeSessionHost {
    /// Opens `root` (`$QUIP_STATE/claude-session`): creates its directories
    /// owner-only, sweeps what ended daemons left ([`sweep::sweep`]), and
    /// takes a new instance. Returns the sweep's report with the host.
    pub fn open(root: impl Into<PathBuf>) -> io::Result<(Self, SweepReport)> {
        let root = root.into();
        private_dir(&root)?;
        let cwd = root.join(CWD_DIR);
        let config = root.join(CONFIG_DIR);
        let run = root.join(RUN_DIR);
        for dir in [&cwd, &config, &run] {
            private_dir(dir)?;
        }
        let report = sweep::sweep(&root);
        let instance = Arc::new(Instance::create(&run)?);
        // Claude Code records the working directory it was started in, so
        // the realpath is the one every step names.
        let cwd = fs::canonicalize(&cwd)?;
        Ok((
            Self {
                root,
                cwd,
                config,
                instance,
            },
            report,
        ))
    }

    /// `$QUIP_STATE/claude-session`.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The neutral working directory's realpath: empty, owner-only, shared
    /// by every step.
    pub fn neutral_cwd(&self) -> &Path {
        &self.cwd
    }

    /// The isolated profile's config dir.
    pub fn isolated_config_dir(&self) -> &Path {
        &self.config
    }

    /// This daemon's instance directory.
    pub fn instance_dir(&self) -> &Path {
        &self.instance.dir
    }

    /// A new, empty step directory with its `s/` and `cc-tmp/`.
    pub fn step(&self) -> io::Result<StepDir> {
        let path = self
            .instance
            .dir
            .join(format!("{STEP_PREFIX}{}", Uuid::now_v7()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let step = StepDir {
            path,
            _instance: Arc::clone(&self.instance),
        };
        for dir in [SESSION_DIR, CC_TMP_DIR] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(step.path.join(dir))?;
        }
        Ok(step)
    }

    /// A fresh `HOME` and config dir for one calibration run (CT §3.4),
    /// removed when dropped, or by the sweep after a crash.
    pub fn calibration_dirs(&self) -> io::Result<CalibrationDirs> {
        let path = self
            .instance
            .dir
            .join(format!("{CALIBRATION_PREFIX}{}", Uuid::now_v7()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let dirs = CalibrationDirs {
            path,
            _instance: Arc::clone(&self.instance),
        };
        for dir in ["home", "config"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(dirs.path.join(dir))?;
        }
        Ok(dirs)
    }
}

/// One step's directory, removed with everything in it when dropped, on
/// every path: success, error, cancel and panic.
#[derive(Debug)]
pub struct StepDir {
    path: PathBuf,
    _instance: Arc<Instance>,
}

impl StepDir {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `CLAUDE_CODE_TMPDIR`.
    pub fn cc_tmp(&self) -> PathBuf {
        self.path.join(CC_TMP_DIR)
    }

    pub fn system_file(&self) -> PathBuf {
        self.path.join(SYSTEM_FILE)
    }

    pub fn overlay_file(&self) -> PathBuf {
        self.path.join(OVERLAY_FILE)
    }

    pub fn debug_file(&self) -> PathBuf {
        self.path.join(DEBUG_FILE)
    }

    pub fn pid_file(&self) -> PathBuf {
        self.path.join(PID_FILE)
    }

    /// Writes the session into `s/`, never replacing a file, and returns
    /// its path.
    pub fn write_session(&self, session: &RenderedSession) -> io::Result<PathBuf> {
        self.create(SESSION_DIR, &session.file_name, &session.bytes)
    }

    /// Writes Quip's system prompt to `system.txt`.
    pub fn write_system(&self, text: &str) -> io::Result<PathBuf> {
        self.create("", SYSTEM_FILE, text.as_bytes())
    }

    /// Writes the overlay's bytes to `overlay.json`.
    pub fn write_overlay(&self, bytes: &[u8]) -> io::Result<PathBuf> {
        self.create("", OVERLAY_FILE, bytes)
    }

    /// Writes `pid`, for the start-up sweep. `create_new` never follows a
    /// link or replaces a file.
    pub(crate) fn write_pid(&self, bytes: &[u8]) -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.pid_file())?;
        file.write_all(bytes)?;
        file.sync_all()
    }

    fn create(&self, dir: &str, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
        let dir = self.path.join(dir);
        match create_new(&dir, name, bytes)? {
            quip_external_session::fs::Created::Written { path } => Ok(path),
            quip_external_session::fs::Created::AlreadyExists { .. } => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the step file exists",
            )),
        }
    }

    /// Removes the directory now. Dropping it tries again.
    pub fn remove(&self) -> io::Result<()> {
        match fs::remove_dir_all(&self.path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }
}

impl Drop for StepDir {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

/// A calibration run's fresh `HOME` and config dir.
#[derive(Debug)]
pub struct CalibrationDirs {
    path: PathBuf,
    _instance: Arc<Instance>,
}

impl CalibrationDirs {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn home(&self) -> PathBuf {
        self.path.join("home")
    }

    pub fn config_dir(&self) -> PathBuf {
        self.path.join("config")
    }
}

impl Drop for CalibrationDirs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o777
    }

    #[test]
    fn the_layout_is_owner_only() {
        let state = tempfile::tempdir().unwrap();
        let root = state.path().join(STATE_DIR);
        let (host, report) = ClaudeSessionHost::open(&root).unwrap();
        assert_eq!(report, SweepReport::default());
        for dir in [
            &root,
            &root.join(CWD_DIR),
            &root.join(CONFIG_DIR),
            &root.join(RUN_DIR),
        ] {
            assert_eq!(mode(dir), 0o700, "{}", dir.display());
        }
        assert_eq!(
            host.neutral_cwd(),
            fs::canonicalize(root.join(CWD_DIR)).unwrap()
        );
        assert_eq!(host.isolated_config_dir(), root.join(CONFIG_DIR));
        assert_eq!(mode(host.instance_dir()), 0o700);
        let instance = host.instance_dir().file_name().unwrap().to_str().unwrap();
        let lock = root.join(RUN_DIR).join(format!("{instance}{LOCK_SUFFIX}"));
        assert_eq!(mode(&lock), 0o600);

        let step = host.step().unwrap();
        assert!(step.path().starts_with(host.instance_dir()));
        let name = step.path().file_name().unwrap().to_str().unwrap();
        let id = name.strip_prefix(STEP_PREFIX).unwrap();
        assert_eq!(Uuid::parse_str(id).unwrap().get_version_num(), 7);
        assert_eq!(mode(step.path()), 0o700);
        assert_eq!(mode(&step.path().join(SESSION_DIR)), 0o700);
        assert_eq!(mode(&step.cc_tmp()), 0o700);
        step.write_system("You are Quip.").unwrap();
        step.write_overlay(b"{}\n").unwrap();
        step.write_pid(b"{}").unwrap();
        for file in [step.system_file(), step.overlay_file(), step.pid_file()] {
            assert_eq!(mode(&file), 0o600, "{}", file.display());
        }
        assert_eq!(
            fs::read_to_string(step.system_file()).unwrap(),
            "You are Quip."
        );
        // Nothing is ever replaced.
        assert_eq!(
            step.write_system("again").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            step.write_pid(b"{}").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        // The neutral cwd stays empty.
        assert_eq!(fs::read_dir(host.neutral_cwd()).unwrap().count(), 0);
    }

    #[test]
    fn a_step_and_a_calibration_leave_nothing_when_dropped() {
        let state = tempfile::tempdir().unwrap();
        let (host, _) = ClaudeSessionHost::open(state.path().join(STATE_DIR)).unwrap();
        let step = host.step().unwrap();
        let path = step.path().to_owned();
        step.write_system("x").unwrap();
        fs::create_dir_all(step.cc_tmp().join("claude-501/deep")).unwrap();
        fs::write(step.cc_tmp().join("claude-501/deep/f"), b"x").unwrap();
        drop(step);
        assert!(!path.exists());

        let calibration = host.calibration_dirs().unwrap();
        let path = calibration.path().to_owned();
        assert_eq!(mode(&calibration.home()), 0o700);
        assert_eq!(mode(&calibration.config_dir()), 0o700);
        fs::write(calibration.config_dir().join(".claude.json"), b"{}").unwrap();
        drop(calibration);
        assert!(!path.exists());
        assert_eq!(fs::read_dir(host.instance_dir()).unwrap().count(), 0);
    }

    #[test]
    fn the_instance_goes_with_its_last_step() {
        let state = tempfile::tempdir().unwrap();
        let root = state.path().join(STATE_DIR);
        let (host, _) = ClaudeSessionHost::open(&root).unwrap();
        let instance = host.instance_dir().to_owned();
        let step = host.step().unwrap();
        drop(host);
        assert!(instance.exists(), "a live step keeps its instance");
        drop(step);
        assert!(!instance.exists());
        assert_eq!(
            fs::read_dir(root.join(RUN_DIR)).unwrap().count(),
            0,
            "the lock file went after the directory"
        );
    }

    #[test]
    fn an_existing_state_dir_is_made_owner_only_and_a_symlink_is_refused() {
        let state = tempfile::tempdir().unwrap();
        let root = state.path().join(STATE_DIR);
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        let (_host, _) = ClaudeSessionHost::open(&root).unwrap();
        assert_eq!(mode(&root), 0o700);

        let other = tempfile::tempdir().unwrap();
        let linked = state.path().join("linked");
        std::os::unix::fs::symlink(other.path(), &linked).unwrap();
        assert!(ClaudeSessionHost::open(&linked).is_err());
    }
}
