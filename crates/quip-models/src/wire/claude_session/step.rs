//! The transport's directories (CT §5.1, §14): under Quip's state, the
//! neutral working directory, the isolated profile's config dir, and one
//! owner-only directory per step; under `/tmp`, each step's scratch
//! directory for `CLAUDE_CODE_TMPDIR`. A step's directories go when it ends.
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
//!         debug.log                            only with audit = "debug-log"
//!         pid                            0600  the child, for the sweep
//!       calibration-<uuidv7>/            0700  a calibration's HOME and config
//! /tmp/quip-cs-<uid>/                    0700  the scratch root, this user's
//!   <instance>/                          0700  made with the instance's first step
//!     <n>/                               0700  step n's CLAUDE_CODE_TMPDIR
//! ```
//!
//! **Scratch.** Claude Code binds its messaging socket at
//! `$CLAUDE_CODE_TMPDIR/cc-socks/<pid>.sock`, and when that path is longer
//! than a Unix socket's path can be (104 bytes on macOS, 108 on Linux) it
//! binds it in a shared per-user directory instead, where a killed step
//! leaves it behind. A directory in the step directory is far too long for
//! that under a real home, so each step's `CLAUDE_CODE_TMPDIR` is a short,
//! numbered directory under the scratch root, owner-only, refused when it
//! isn't this user's ([`MAX_SOCKET_PATH`], [`socket_path_len`]). It goes
//! with its step, the instance's with the instance, and the sweep removes an
//! ended instance's by its name.
//!
//! Each daemon instance holds an exclusive advisory lock on its
//! `<instance>.lock` for as long as it lives, and the kernel drops it when
//! the process dies. The lock file is locked under a temporary name and then
//! renamed into place, and it is created before the instance's directories
//! and removed after them, so a directory whose lock can be taken, or which
//! has no lock file, belongs to a daemon that is gone ([`super::sweep`]).

use super::sweep::{self, SweepReport};
use quip_external_session::{claude::write::RenderedSession, fs::create_new};
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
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
pub const DEBUG_FILE: &str = "debug.log";

/// The scratch root's name in `/tmp`, before this user's id.
pub const SCRATCH_PREFIX: &str = "quip-cs-";

/// The longest path a Unix socket can have, less its terminating NUL:
/// `sun_path` holds 108 bytes on Linux and 104 on macOS.
pub const MAX_SOCKET_PATH: usize = if cfg!(target_os = "linux") { 107 } else { 103 };

/// How long the path of Claude Code's messaging socket is for the
/// `CLAUDE_CODE_TMPDIR` `cc_tmp`: `<cc_tmp>/cc-socks/<pid>.sock`, with the
/// longest process id. Claude Code binds the socket in a shared per-user
/// directory instead when this is over [`MAX_SOCKET_PATH`].
pub fn socket_path_len(cc_tmp: &Path) -> usize {
    const SUFFIX: usize = "/cc-socks/".len() + "4294967295".len() + ".sock".len();
    cc_tmp.as_os_str().len() + SUFFIX
}

/// The scratch root [`ClaudeSessionHost::open`] uses: `quip-cs-<uid>` in
/// `/tmp`, by its realpath, so that no step's socket path runs through a
/// symbolic link.
pub fn default_scratch_root() -> PathBuf {
    let tmp = fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
    tmp.join(format!(
        "{SCRATCH_PREFIX}{}",
        rustix::process::geteuid().as_raw()
    ))
}

/// Creates `path` owner-only, or makes an existing directory owner-only.
/// Refuses a symbolic link, anything that isn't a directory, and a
/// directory another user owns, as one in a shared `/tmp` can be.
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
            if metadata.uid() != rustix::process::geteuid().as_raw() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "another user's directory",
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

/// `path` when it is a directory, not a link, that this user owns.
pub(crate) fn own_dir(path: &Path) -> Option<&Path> {
    let metadata = fs::symlink_metadata(path).ok()?;
    (metadata.file_type().is_dir() && metadata.uid() == rustix::process::geteuid().as_raw())
        .then_some(path)
}

/// Removes `path` and everything in it, never following a link. Whether
/// it is gone.
pub(crate) fn remove_all(path: &Path) -> bool {
    match fs::remove_dir_all(path) {
        Ok(()) => true,
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    }
}

/// The transport's directories, and this daemon's instance under `run/`
/// and the scratch root. Clones share the instance.
#[derive(Clone, Debug)]
pub struct ClaudeSessionHost {
    root: PathBuf,
    cwd: PathBuf,
    config: PathBuf,
    instance: Arc<Instance>,
}

/// One daemon's directory under `run/` and under the scratch root, and the
/// lock it holds. Removed, with the lock file after them, when the last step
/// and the host are gone.
#[derive(Debug)]
pub(crate) struct Instance {
    dir: PathBuf,
    lock_path: PathBuf,
    /// The scratch root, `/tmp/quip-cs-<uid>` but for tests.
    scratch_root: PathBuf,
    /// `<scratch root>/<instance>`, made with the first step.
    scratch: PathBuf,
    /// Steps begun, which number their scratch directories.
    steps: AtomicU64,
    /// Held, never read: the lock lives as long as the file is open.
    _lock: fs::File,
}

impl Instance {
    /// Takes a new instance under `run`. A daemon starting at the same
    /// moment can sweep a lock file still under its temporary name, so a
    /// failed attempt is retried with a new name.
    fn create(run: &Path, scratch_root: &Path) -> io::Result<Self> {
        let mut attempt = 0;
        loop {
            match Self::try_create(run, scratch_root) {
                Err(error) if attempt < 3 && error.kind() != io::ErrorKind::PermissionDenied => {
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    fn try_create(run: &Path, scratch_root: &Path) -> io::Result<Self> {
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
            scratch_root: scratch_root.to_owned(),
            scratch: scratch_root.join(&id),
            steps: AtomicU64::new(0),
            _lock: lock,
        })
    }

    /// Makes a step's scratch directory, and the root and the instance's
    /// directory above it when they are missing: a `/tmp` cleaner, or
    /// another daemon removing the root it found empty, can take them
    /// between steps.
    fn make_scratch(&self, step: &Path) -> io::Result<()> {
        let mut attempt = 0;
        loop {
            let made = private_dir(&self.scratch_root)
                .and_then(|()| private_dir(&self.scratch))
                .and_then(|()| fs::DirBuilder::new().mode(0o700).create(step));
            match made {
                Err(error) if error.kind() == io::ErrorKind::NotFound && attempt < 3 => {
                    attempt += 1;
                }
                other => return other,
            }
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        // The directories first, then the lock file: a directory without a
        // lock file is a leftover the next sweep removes, and the sweep
        // finds the scratch by the instance's name. The scratch root goes
        // too when no other instance has anything in it.
        let scratch = remove_all(&self.scratch);
        let _ = fs::remove_dir(&self.scratch_root);
        if remove_all(&self.dir) && scratch {
            let _ = fs::remove_file(&self.lock_path);
        }
    }
}

impl ClaudeSessionHost {
    /// Opens `root` (`$QUIP_STATE/claude-session`): creates its directories
    /// owner-only, sweeps what ended daemons left ([`sweep::sweep`]), and
    /// takes a new instance, its scratch under [`default_scratch_root`].
    /// Returns the sweep's report with the host.
    pub fn open(root: impl Into<PathBuf>) -> io::Result<(Self, SweepReport)> {
        Self::open_with_scratch(root, default_scratch_root())
    }

    /// [`Self::open`] with the steps' scratch under `scratch_root`, a
    /// realpath short enough for [`socket_path_len`], instead of
    /// [`default_scratch_root`]: for tests, which keep theirs apart.
    pub fn open_with_scratch(
        root: impl Into<PathBuf>,
        scratch_root: impl Into<PathBuf>,
    ) -> io::Result<(Self, SweepReport)> {
        let root = root.into();
        let scratch_root = scratch_root.into();
        private_dir(&root)?;
        let cwd = root.join(CWD_DIR);
        let config = root.join(CONFIG_DIR);
        let run = root.join(RUN_DIR);
        for dir in [&cwd, &config, &run] {
            private_dir(dir)?;
        }
        let report = sweep::sweep_with_scratch(&root, &scratch_root);
        let instance = Arc::new(Instance::create(&run, &scratch_root)?);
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

    /// The scratch root.
    pub fn scratch_root(&self) -> &Path {
        &self.instance.scratch_root
    }

    /// This daemon's directory under the scratch root, which holds its
    /// steps' scratch directories once it has had one.
    pub fn instance_scratch(&self) -> &Path {
        &self.instance.scratch
    }

    /// A new, empty step directory with its `s/`, and the step's new,
    /// empty scratch directory.
    pub fn step(&self) -> io::Result<StepDir> {
        let path = self
            .instance
            .dir
            .join(format!("{STEP_PREFIX}{}", Uuid::now_v7()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let number = self.instance.steps.fetch_add(1, Ordering::Relaxed) + 1;
        let step = StepDir {
            path,
            scratch: self.instance.scratch.join(format!("{number:x}")),
            _instance: Arc::clone(&self.instance),
        };
        fs::DirBuilder::new()
            .mode(0o700)
            .create(step.path.join(SESSION_DIR))?;
        self.instance.make_scratch(&step.scratch)?;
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

/// One step's directory and its scratch directory, removed with
/// everything in them when dropped, on every path: success, error, cancel
/// and panic.
#[derive(Debug)]
pub struct StepDir {
    path: PathBuf,
    scratch: PathBuf,
    _instance: Arc<Instance>,
}

impl StepDir {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `CLAUDE_CODE_TMPDIR`: the step's scratch directory, under the
    /// scratch root rather than in the step directory, so that Claude Code's
    /// socket path fits ([`socket_path_len`]).
    pub fn cc_tmp(&self) -> PathBuf {
        self.scratch.clone()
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

    /// Makes `debug.log` empty and owner-only for `--debug-file`. Claude
    /// Code 2.1.341 appends to a debug file that exists and keeps its mode;
    /// one it makes itself gets its own mode, 0644 under the usual umask.
    pub fn create_debug_file(&self) -> io::Result<PathBuf> {
        self.create("", DEBUG_FILE, &[])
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

    /// Removes the directory and the scratch directory now. Dropping it
    /// tries again.
    pub fn remove(&self) -> io::Result<()> {
        let gone = |removed: io::Result<()>| match removed {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        };
        let scratch = gone(fs::remove_dir_all(&self.scratch));
        gone(fs::remove_dir_all(&self.path)).and(scratch)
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

/// Test layouts with a scratch root of their own.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// A test's state and scratch: the scratch root is short, in `/tmp`, a
    /// realpath, and removed with the guards.
    pub(crate) struct Layout {
        pub state: tempfile::TempDir,
        pub scratch_parent: tempfile::TempDir,
    }

    impl Layout {
        pub(crate) fn new() -> Self {
            Self {
                state: tempfile::tempdir().unwrap(),
                scratch_parent: tempfile::Builder::new()
                    .prefix("qcs")
                    .tempdir_in("/tmp")
                    .unwrap(),
            }
        }

        /// `$QUIP_STATE/claude-session`.
        pub(crate) fn root(&self) -> PathBuf {
            self.state.path().join(STATE_DIR)
        }

        pub(crate) fn scratch_root(&self) -> PathBuf {
            fs::canonicalize(self.scratch_parent.path())
                .unwrap()
                .join("root")
        }

        pub(crate) fn open(&self) -> (ClaudeSessionHost, SweepReport) {
            self.open_at(&self.root())
        }

        pub(crate) fn open_at(&self, root: &Path) -> (ClaudeSessionHost, SweepReport) {
            ClaudeSessionHost::open_with_scratch(root, self.scratch_root()).unwrap()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::Layout, *};

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o777
    }

    #[test]
    fn the_layout_is_owner_only() {
        let layout = Layout::new();
        let root = layout.root();
        let (host, report) = layout.open();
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
        assert_eq!(host.scratch_root(), layout.scratch_root());
        assert_eq!(
            host.instance_scratch(),
            layout.scratch_root().join(instance)
        );
        assert!(
            !host.scratch_root().exists(),
            "the scratch comes with the first step"
        );

        let step = host.step().unwrap();
        assert!(step.path().starts_with(host.instance_dir()));
        let name = step.path().file_name().unwrap().to_str().unwrap();
        let id = name.strip_prefix(STEP_PREFIX).unwrap();
        assert_eq!(Uuid::parse_str(id).unwrap().get_version_num(), 7);
        assert_eq!(mode(step.path()), 0o700);
        assert_eq!(mode(&step.path().join(SESSION_DIR)), 0o700);
        assert_eq!(step.cc_tmp(), host.instance_scratch().join("1"));
        for dir in [host.scratch_root(), host.instance_scratch(), &step.cc_tmp()] {
            assert_eq!(mode(dir), 0o700, "{}", dir.display());
        }
        assert_eq!(fs::read_dir(step.cc_tmp()).unwrap().count(), 0);
        assert!(socket_path_len(&step.cc_tmp()) <= MAX_SOCKET_PATH);
        assert_eq!(
            host.step().unwrap().cc_tmp(),
            host.instance_scratch().join("2")
        );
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

    /// The default scratch root is this user's directory in `/tmp`, by its
    /// realpath, and a step's scratch under it leaves room for the longest
    /// socket path even with the longest user id and step number.
    #[test]
    fn the_default_scratch_root_fits_any_step_socket() {
        let root = default_scratch_root();
        let uid = rustix::process::geteuid().as_raw();
        assert_eq!(
            root.file_name().unwrap().to_str().unwrap(),
            format!("{SCRATCH_PREFIX}{uid}")
        );
        assert_eq!(root.parent().unwrap(), fs::canonicalize("/tmp").unwrap());
        let longest = root
            .parent()
            .unwrap()
            .join(format!("{SCRATCH_PREFIX}{}", u32::MAX))
            .join(Uuid::now_v7().simple().to_string())
            .join(format!("{:x}", u32::MAX));
        assert!(
            socket_path_len(&longest) <= MAX_SOCKET_PATH,
            "{} bytes",
            socket_path_len(&longest)
        );
    }

    #[test]
    fn a_step_and_a_calibration_leave_nothing_when_dropped() {
        let layout = Layout::new();
        let (host, _) = layout.open();
        let step = host.step().unwrap();
        let path = step.path().to_owned();
        let scratch = step.cc_tmp();
        step.write_system("x").unwrap();
        fs::create_dir_all(scratch.join("claude-501/deep")).unwrap();
        fs::write(scratch.join("claude-501/deep/f"), b"x").unwrap();
        drop(step);
        assert!(!path.exists());
        assert!(!scratch.exists());
        assert_eq!(fs::read_dir(host.instance_scratch()).unwrap().count(), 0);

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
        let layout = Layout::new();
        let root = layout.root();
        let (host, _) = layout.open();
        let instance = host.instance_dir().to_owned();
        let scratch = host.instance_scratch().to_owned();
        let step = host.step().unwrap();
        drop(host);
        assert!(instance.exists(), "a live step keeps its instance");
        assert!(scratch.exists());
        drop(step);
        assert!(!instance.exists());
        assert_eq!(
            fs::read_dir(root.join(RUN_DIR)).unwrap().count(),
            0,
            "the lock file went after the directory"
        );
        assert!(
            !layout.scratch_root().exists(),
            "the scratch root goes once it is empty"
        );
    }

    /// The scratch root, and the instance's directory in it, are made again
    /// when a `/tmp` cleaner or another daemon removed them between steps;
    /// another daemon's instance keeps the root.
    #[test]
    fn the_scratch_is_made_again_and_shared_roots_stay() {
        let layout = Layout::new();
        let (host, _) = layout.open();
        drop(host.step().unwrap());
        fs::remove_dir_all(layout.scratch_root()).unwrap();
        let step = host.step().unwrap();
        assert!(step.cc_tmp().is_dir());

        let (other, _) = layout.open();
        let theirs = other.step().unwrap();
        drop(step);
        drop(host);
        assert!(theirs.cc_tmp().is_dir(), "another instance keeps the root");
        drop(theirs);
        drop(other);
        assert!(!layout.scratch_root().exists());
    }

    /// A scratch root that is a link, or not a directory, is refused, and
    /// nothing is made through it.
    #[test]
    fn a_scratch_root_that_is_not_a_private_directory_is_refused() {
        let layout = Layout::new();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), layout.scratch_root()).unwrap();
        let (host, _) = layout.open();
        let refused = host.step().unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        assert_eq!(
            fs::read_dir(host.instance_dir()).unwrap().count(),
            0,
            "the step directory went too"
        );
        drop(host);

        fs::remove_file(layout.scratch_root()).unwrap();
        fs::write(layout.scratch_root(), b"").unwrap();
        let (host, _) = layout.open();
        assert!(host.step().is_err());

        // An existing root with group or other bits is made owner-only.
        fs::remove_file(layout.scratch_root()).unwrap();
        fs::create_dir(layout.scratch_root()).unwrap();
        fs::set_permissions(layout.scratch_root(), fs::Permissions::from_mode(0o755)).unwrap();
        let step = host.step().unwrap();
        assert_eq!(mode(&layout.scratch_root()), 0o700);
        drop(step);
    }

    #[test]
    fn an_existing_state_dir_is_made_owner_only_and_a_symlink_is_refused() {
        let layout = Layout::new();
        let root = layout.root();
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        let (_host, _) = layout.open();
        assert_eq!(mode(&root), 0o700);

        let other = tempfile::tempdir().unwrap();
        let linked = layout.state.path().join("linked");
        std::os::unix::fs::symlink(other.path(), &linked).unwrap();
        assert!(ClaudeSessionHost::open_with_scratch(&linked, layout.scratch_root()).is_err());
    }
}
