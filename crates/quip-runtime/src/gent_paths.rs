use std::{
    env,
    ffi::OsStr,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Discover only known installations. Client and server must agree on the
/// executable and private node before the terminal can start the helper.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Discovery {
    pub(crate) node: PathBuf,
    bins: Arc<[PathBuf]>,
    pub(crate) home: Option<PathBuf>,
}

impl Discovery {
    #[cfg(feature = "server")]
    pub(crate) fn installed() -> Self {
        Self::local()
    }

    fn local() -> Self {
        // An installed server can contact a live node even from a daemon
        // with a temporary state directory. Offline tests inject their own
        // server locations and must never discover the host's installation.
        #[cfg(feature = "server")]
        if quip_models::external::egress::non_loopback_denied() {
            return Self::default();
        }
        let Some(home) = env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
        else {
            return Self::default();
        };
        let node = env::var_os("GENT_HOME").map_or_else(|| home.join(".gent"), PathBuf::from);
        let cargo = env::var_os("CARGO_HOME").map_or_else(|| home.join(".cargo"), PathBuf::from);
        let mut discovery = Self::from_paths(
            node,
            &env::var_os("PATH").unwrap_or_default(),
            vec![
                cargo.join("bin"),
                home.join(".local/bin"),
                home.join("bin"),
                "/opt/homebrew/bin".into(),
                "/usr/local/bin".into(),
                "/usr/bin".into(),
            ],
        );
        discovery.home = Some(home);
        discovery
    }

    /// PATH only orders known installation directories. A service may
    /// have a minimal PATH that omits Cargo entirely.
    pub(crate) fn from_paths(node: PathBuf, path: &OsStr, mut bins: Vec<PathBuf>) -> Self {
        bins.retain(|dir| dir.is_absolute());
        bins.sort_by_key(|dir| {
            env::split_paths(path)
                .position(|item| item == *dir)
                .unwrap_or(usize::MAX)
        });
        Self {
            node,
            bins: bins.into(),
            home: None,
        }
    }

    pub(crate) fn executable(&self) -> Option<PathBuf> {
        // Gent requires a private node. Never initialize one for the user.
        if !self.node.is_absolute() {
            return None;
        }
        let node = fs::symlink_metadata(&self.node).ok()?;
        if !node.is_dir()
            || node.uid() != rustix::process::geteuid().as_raw()
            || node.mode() & 0o077 != 0
            || !trusted_parents(&self.node, true)
        {
            return None;
        }
        self.bins.iter().map(|dir| dir.join("gent")).find(|file| {
            fs::symlink_metadata(file).is_ok_and(|meta| {
                meta.is_file()
                    && trusted_owner(&meta)
                    && meta.mode() & 0o022 == 0
                    && meta.mode() & 0o111 != 0
                    && trusted_parents(file, true)
            })
        })
    }
}

fn trusted_owner(meta: &fs::Metadata) -> bool {
    meta.uid() == 0 || meta.uid() == rustix::process::geteuid().as_raw()
}

fn trusted_parents(path: &Path, allow_primary_group: bool) -> bool {
    path.ancestors().skip(1).all(|dir| {
        fs::symlink_metadata(dir).is_ok_and(|meta| {
            // A sticky parent such as /tmp protects the next owned
            // directory from being replaced by another user.
            meta.is_dir()
                && trusted_owner(&meta)
                && (meta.mode() & 0o022 == 0
                    || meta.mode() & 0o1000 != 0
                    // Cargo commonly creates ~/.cargo with mode 0775
                    // under a per-user primary group and umask 0002.
                    || (allow_primary_group && meta.mode() & 0o002 == 0
                        && meta.uid() == rustix::process::geteuid().as_raw()
                        && meta.gid() == rustix::process::getegid().as_raw()))
        })
    })
}

/// Keep the verified executable alive until the terminal has finished
/// spawning Gent. A primary group can contain other users.
pub struct VerifiedGentLaunch {
    launch: quip_types::GentSecretLaunch,
    #[cfg(target_os = "linux")]
    _file: fs::File,
}

impl VerifiedGentLaunch {
    pub fn launch(&self) -> &quip_types::GentSecretLaunch {
        &self.launch
    }
}

/// Independently resolve a local helper. A forwarded connection must never
/// request a launch, even if both machines happen to use the same paths.
pub fn trusted_gent_launch(launch: &quip_types::GentSecretLaunch) -> Option<VerifiedGentLaunch> {
    Discovery::local().verify(launch)
}

impl Discovery {
    fn verify(&self, launch: &quip_types::GentSecretLaunch) -> Option<VerifiedGentLaunch> {
        if self.node != launch.home
            || self.executable()? != launch.executable
            || !trusted_parents(&launch.home, false)
        {
            return None;
        }
        // Linux can execute the exact open file even if a group-writable
        // Cargo directory changes while we wait for the foreground tty.
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{Mode, OFlags, open};
            use std::os::fd::AsRawFd;
            let file = fs::File::from(
                open(
                    &launch.executable,
                    OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .ok()?,
            );
            let meta = file.metadata().ok()?;
            if !meta.is_file()
                || !trusted_owner(&meta)
                || meta.mode() & 0o022 != 0
                || meta.mode() & 0o111 == 0
                || launch.binary != meta.into()
            {
                return None;
            }
            let mut launch = launch.clone();
            launch.executable = format!("/proc/self/fd/{}", file.as_raw_fd()).into();
            if launch.binary != fs::metadata(&launch.executable).ok()?.into() {
                return None;
            }
            Some(VerifiedGentLaunch {
                launch,
                _file: file,
            })
        }
        // Without a descriptor launch, require the whole path to be
        // protected against replacement by other users.
        #[cfg(not(target_os = "linux"))]
        {
            if !trusted_parents(&launch.executable, false)
                || launch.binary != fs::symlink_metadata(&launch.executable).ok()?.into()
            {
                return None;
            }
            Some(VerifiedGentLaunch {
                launch: launch.clone(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn private_entry_requires_the_registered_executable_and_protected_node() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let home = root.join("node");
        let bin = root.join("bin");
        fs::create_dir(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(&bin).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let executable = bin.join("gent");
        #[cfg(target_os = "linux")]
        fs::copy("/usr/bin/true", &executable).unwrap();
        #[cfg(not(target_os = "linux"))]
        fs::write(&executable, b"first").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let local = Discovery::from_paths(home.clone(), OsStr::new(""), vec![bin.clone()]);
        let launch = quip_types::GentSecretLaunch {
            binary: fs::metadata(&executable).unwrap().into(),
            executable: executable.clone(),
            home,
            request_id: String::new(),
            chat_id: String::new(),
            registration_generation: 1,
            node_id: String::new(),
            expires_at: 0,
        };
        assert!(local.verify(&launch).is_some());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(local.verify(&launch).is_none());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o775)).unwrap();
        #[cfg(not(target_os = "linux"))]
        assert!(local.verify(&launch).is_none());
        #[cfg(target_os = "linux")]
        let pinned = local.verify(&launch).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        fs::rename(&executable, bin.join("old")).unwrap();
        fs::write(&executable, b"other").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(local.executable().as_ref(), Some(&executable));
        assert!(local.verify(&launch).is_none());
        #[cfg(target_os = "linux")]
        assert!(
            std::process::Command::new(&pinned.launch().executable)
                .env_clear()
                .status()
                .unwrap()
                .success()
        );
    }
}
