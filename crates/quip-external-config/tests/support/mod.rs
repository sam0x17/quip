//! Fakes for the injected inputs: a rooted file tree, an environment view
//! and a recording spawner. Every fixture here is synthetic.
#![allow(dead_code)]

pub mod sentinel;

use quip_external_config::{
    CliQuery, EnvView, FileKind, Fs, ReadError, RootedFs, SpawnError, SpawnOutput, Spawner,
};
use std::{
    cell::RefCell,
    collections::HashMap,
    io,
    path::{Path, PathBuf},
};

/// A temporary directory that stands in for `/`.
pub struct Tree {
    root: tempfile::TempDir,
}

impl Tree {
    pub fn new() -> Self {
        Self {
            root: tempfile::tempdir().unwrap(),
        }
    }

    /// Writes `contents` at the absolute virtual `path`.
    pub fn file(&self, path: &str, contents: &str) -> &Self {
        let host = self.host(path);
        std::fs::create_dir_all(host.parent().unwrap()).unwrap();
        std::fs::write(host, contents).unwrap();
        self
    }

    pub fn dir(&self, path: &str) -> &Self {
        std::fs::create_dir_all(self.host(path)).unwrap();
        self
    }

    pub fn host(&self, path: &str) -> PathBuf {
        self.root.path().join(path.trim_start_matches('/'))
    }

    pub fn fs(&self) -> RootedFs {
        RootedFs::new(self.root.path()).unwrap()
    }
}

/// A [`Tree`]'s file system that records every path it is asked about.
pub struct RecordingFs {
    inner: RootedFs,
    pub paths: RefCell<Vec<PathBuf>>,
}

impl RecordingFs {
    pub fn new(tree: &Tree) -> Self {
        Self {
            inner: tree.fs(),
            paths: RefCell::default(),
        }
    }

    /// The recorded paths under `dir`.
    pub fn under(&self, dir: &str) -> Vec<PathBuf> {
        self.paths
            .borrow()
            .iter()
            .filter(|path| path.starts_with(dir))
            .cloned()
            .collect()
    }
}

impl Fs for RecordingFs {
    fn read(&self, path: &Path, limit: u64) -> Result<Vec<u8>, ReadError> {
        self.paths.borrow_mut().push(path.to_owned());
        self.inner.read(path, limit)
    }

    fn kind(&self, path: &Path) -> io::Result<FileKind> {
        self.paths.borrow_mut().push(path.to_owned());
        self.inner.kind(path)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        self.paths.borrow_mut().push(path.to_owned());
        self.inner.canonicalize(path)
    }
}

pub fn env(pairs: &[(&str, &str)]) -> EnvView {
    EnvView::from_vars(pairs.iter().map(|(name, value)| (*name, *value)))
}

/// Answers queries from a table and records each one.
#[derive(Default)]
pub struct FakeSpawner {
    answers: HashMap<CliQuery, Result<Vec<u8>, SpawnError>>,
    pub calls: RefCell<Vec<CliQuery>>,
}

impl FakeSpawner {
    pub fn answer(mut self, query: CliQuery, stdout: &str) -> Self {
        self.answers.insert(query, Ok(stdout.as_bytes().to_vec()));
        self
    }

    pub fn fail(mut self, query: CliQuery, error: SpawnError) -> Self {
        self.answers.insert(query, Err(error));
        self
    }
}

impl Spawner for FakeSpawner {
    fn run(&self, query: CliQuery, _env: &EnvView) -> Result<SpawnOutput, SpawnError> {
        self.calls.borrow_mut().push(query);
        match self.answers.get(&query) {
            Some(Ok(stdout)) => Ok(SpawnOutput {
                stdout: stdout.clone(),
            }),
            Some(Err(error)) => Err(*error),
            None => Err(SpawnError::NotFound),
        }
    }
}

pub fn path(text: &str) -> &Path {
    Path::new(text)
}
