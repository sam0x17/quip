#[cfg(feature = "client")]
use std::time::Duration;
use std::{
    env, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct RuntimePaths {
    pub state: PathBuf,
    pub config: PathBuf,
    /// The socket forwards to another computer. Its filesystem and
    /// environment belong to the remote account.
    pub remote: bool,
    /// Sent at connect time, including reconnects and secondary sockets.
    pub launch: std::sync::Arc<quip_types::LaunchResources>,
}

impl RuntimePaths {
    pub fn new(state: impl AsRef<Path>, config: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self {
            state: absolute(state.as_ref())?,
            config: absolute(config.as_ref())?,
            remote: false,
            launch: Default::default(),
        })
    }

    pub fn from_environment() -> io::Result<Self> {
        let state = env::var_os("QUIP_HOME").or_else(|| env::var_os("STRAPON_HOME"));
        let config = env::var_os("QUIP_CONFIG_HOME").or_else(|| env::var_os("STRAPON_CONFIG_HOME"));
        if let (Some(state), Some(config)) = (&state, &config) {
            return Self::new(Path::new(state), Path::new(config));
        }
        let home = env::var_os("HOME").map(PathBuf::from).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "HOME is unset; provide explicit state/config directories",
            )
        })?;
        let defaults = Self::home_defaults(&home)?;
        Self::new(
            state.map(PathBuf::from).unwrap_or(defaults.state),
            config.map(PathBuf::from).unwrap_or(defaults.config),
        )
    }

    fn home_defaults(home: &Path) -> io::Result<Self> {
        let quip = Self::new(home.join(".local/share/quip"), home.join(".quip"))?;
        let legacy = Self::new(home.join(".local/share/strapon"), home.join(".strapon"))?;
        // Prefer an established state/config binding over a configuration-only
        // directory. Always choose the pair together so the renamed client and
        // the previous managed daemon refer to the same journal.
        if quip.state.join("binding.json").try_exists()? {
            return Ok(quip);
        }
        if legacy.state.join("binding.json").try_exists()? {
            return Ok(legacy);
        }
        if !quip.config.join("settings.toml").try_exists()?
            && legacy.config.join("settings.toml").try_exists()?
        {
            return Ok(legacy);
        }
        Ok(quip)
    }

    pub fn is_remote(&self) -> bool {
        self.remote
    }

    pub fn socket(&self) -> PathBuf {
        self.state.join("daemon.sock")
    }
    pub fn database(&self) -> PathBuf {
        self.state.join("journal.sqlite3")
    }
}

#[cfg(feature = "client")]
pub(crate) const MODEL_VERIFICATION_LOCK: &str = "model-startup-verification.lock";

/// During Mac migration the daemon can spend minutes rehashing installed
/// models before it opens its socket. Only a live verifier earns extra time.
/// A file left behind by a previous start is normal.
#[cfg(feature = "client")]
pub(crate) fn model_verification_running(paths: &RuntimePaths) -> bool {
    use rustix::fs::{Mode, OFlags, open};
    use std::os::unix::fs::MetadataExt;

    if paths.is_remote() || !cfg!(any(target_os = "macos", test)) {
        return false;
    }
    let Ok(fd) = open(
        paths.config.join(MODEL_VERIFICATION_LOCK),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return false;
    };
    let file = std::fs::File::from(fd);
    file.metadata().is_ok_and(|meta| {
        meta.is_file()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o077 == 0
            && meta.nlink() == 1
    }) && matches!(
        file.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    )
}

/// Last time a single startup wait saw verification in progress. Allow
/// the daemon its usual startup time after verification, but cap the extra
/// wait even if a verifier stalls or the service keeps restarting.
#[cfg(feature = "client")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VerificationWait {
    last: Option<Duration>,
    active: bool,
}

#[cfg(feature = "client")]
impl VerificationWait {
    pub(crate) const LIMIT: Duration = Duration::from_secs(10 * 60);

    pub(crate) fn sample(&mut self, paths: &RuntimePaths, elapsed: Duration) {
        self.active = model_verification_running(paths);
        if self.active {
            self.last = Some(elapsed.min(Self::LIMIT));
        }
    }

    /// The most recent observation saw an active model check.
    pub fn active(&self) -> bool {
        self.active
    }

    pub(crate) fn extra(&self) -> Duration {
        self.last.unwrap_or_default()
    }

    #[cfg(feature = "server")]
    pub(crate) fn extends(
        &mut self,
        paths: &RuntimePaths,
        elapsed: Duration,
        grace: Duration,
    ) -> bool {
        self.sample(paths, elapsed);
        self.last.is_some_and(|last| elapsed < last + grace)
    }
}

fn absolute(path: &Path) -> io::Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "runtime directory is empty",
        ));
    }
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        env::current_dir()?.join(path)
    };
    match std::fs::canonicalize(&absolute) {
        Ok(canonical) => Ok(canonical),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(absolute),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "client")]
    #[test]
    fn only_a_private_single_link_verification_file_with_an_exclusive_lock_counts() {
        use std::{
            fs,
            os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink},
        };
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path(), root.path()).unwrap();
        let notice = paths.config.join(MODEL_VERIFICATION_LOCK);
        assert!(!model_verification_running(&paths));
        assert!(!notice.exists());
        let file = fs::File::options()
            .read(true)
            .write(true)
            .mode(0o600)
            .create_new(true)
            .open(&notice)
            .unwrap();
        file.try_lock_shared().unwrap();
        assert!(!model_verification_running(&paths));
        file.unlock().unwrap();
        file.try_lock().unwrap();
        assert!(model_verification_running(&paths));
        file.set_permissions(fs::Permissions::from_mode(0o644))
            .unwrap();
        assert!(!model_verification_running(&paths));
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();
        let other = paths.config.join("other");
        fs::hard_link(&notice, &other).unwrap();
        assert!(!model_verification_running(&paths));
        fs::remove_file(&notice).unwrap();
        symlink(other, notice).unwrap();
        assert!(!model_verification_running(&paths));
    }

    #[test]
    fn renamed_client_preserves_the_legacy_pair_until_a_new_journal_is_bound() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap();
        let default = RuntimePaths::home_defaults(&home).unwrap();
        assert_eq!(default.state, home.join(".local/share/quip"));
        assert_eq!(default.config, home.join(".quip"));

        let legacy_state = home.join(".local/share/strapon");
        std::fs::create_dir_all(&legacy_state).unwrap();
        std::fs::write(legacy_state.join("binding.json"), "{}").unwrap();
        std::fs::create_dir(home.join(".quip")).unwrap();
        std::fs::write(home.join(".quip/settings.toml"), "").unwrap();
        let upgraded = RuntimePaths::home_defaults(&home).unwrap();
        assert_eq!(upgraded.state, legacy_state);
        assert_eq!(upgraded.config, home.join(".strapon"));

        std::fs::create_dir(home.join(".local/share/quip")).unwrap();
        std::fs::write(home.join(".local/share/quip/binding.json"), "{}").unwrap();
        let fresh = RuntimePaths::home_defaults(&home).unwrap();
        assert_eq!(fresh.state, default.state);
        assert_eq!(fresh.config, default.config);
    }
}
