use std::{
    env, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct RuntimePaths {
    pub state: PathBuf,
    pub config: PathBuf,
}

impl RuntimePaths {
    pub fn new(state: impl AsRef<Path>, config: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self {
            state: absolute(state.as_ref())?,
            config: absolute(config.as_ref())?,
        })
    }

    pub fn from_environment() -> io::Result<Self> {
        let home = || {
            env::var_os("HOME").map(PathBuf::from).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "HOME is unset; provide explicit state/config directories",
                )
            })
        };
        let state = match env::var_os("STRAPON_HOME") {
            Some(value) => PathBuf::from(value),
            None => home()?.join(".local/share/strapon"),
        };
        let config = match env::var_os("STRAPON_CONFIG_HOME") {
            Some(value) => PathBuf::from(value),
            None => home()?.join(".strapon"),
        };
        Self::new(state, config)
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
