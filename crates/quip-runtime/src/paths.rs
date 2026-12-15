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
