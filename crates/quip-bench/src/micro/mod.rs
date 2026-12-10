//! Microbenchmarks (performance design 4.9): the groups in [`GROUPS`], which
//! the criterion target `src/benches/micro.rs` runs.
//!
//! Each [`Case`] is a [`Routine`] that times its own operations, so
//! criterion only chooses iteration counts and summarizes. Setup happens
//! outside every timing: fixtures, state copies and daemons while a group's
//! cases are built, and connections before each run. At [`Scale::Test`],
//! under `cargo test`, which runs each case once, every group works on the
//! `tail` fixture and small inputs so that the whole target stays within
//! seconds; at [`Scale::Full`], under `cargo bench`, on the fixtures and
//! sizes the catalog names. Case IDs are the same at both scales. An
//! operation that fails panics, which fails the benchmark.

mod ipc;
mod mail;
mod projection;
mod search;
mod store;
mod stream;
mod tui;

use crate::{
    Error,
    fixtures::{Fixture, FixtureCache},
    guard::Guard,
    synth::{DEFAULT_SEED, Profile},
};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tempfile::TempDir;

/// The groups this module provides, in the order the target runs them.
pub const GROUPS: [&str; 7] = [
    "projection",
    "stream",
    "search",
    "mail",
    "ipc",
    "store",
    "tui",
];

/// How large the inputs are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scale {
    /// `cargo test`: one iteration of each case on the `tail` fixture.
    Test,
    /// `cargo bench`: the catalog's fixtures and sizes.
    Full,
}

impl Scale {
    /// Criterion's own rule: `--bench` without `--test` measures; anything
    /// else, as when `cargo test` runs the target, only tests.
    pub fn from_args<I>(args: I) -> Self
    where
        I: IntoIterator,
        I::Item: AsRef<OsStr>,
    {
        let (mut bench, mut test) = (false, false);
        for arg in args {
            match arg.as_ref().to_str() {
                Some("--bench") => bench = true,
                Some("--test") => test = true,
                _ => {}
            }
        }
        if bench && !test {
            Scale::Full
        } else {
            Scale::Test
        }
    }

    /// `test` at test scale, otherwise `full`.
    pub fn pick<T>(self, test: T, full: T) -> T {
        match self {
            Scale::Test => test,
            Scale::Full => full,
        }
    }
}

/// What one iteration processes, for criterion's rates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Throughput {
    Bytes(u64),
    Elements(u64),
}

/// A benchmarked operation.
pub trait Routine {
    /// Runs the operation `iterations` times and returns the time that took,
    /// leaving out any setup.
    fn run(&mut self, iterations: u64) -> Duration;
}

impl<F: FnMut(u64) -> Duration> Routine for F {
    fn run(&mut self, iterations: u64) -> Duration {
        self(iterations)
    }
}

/// One benchmark of a group.
pub struct Case {
    /// The ID within its group, such as `load_context/long-active`.
    pub id: String,
    pub throughput: Option<Throughput>,
    pub routine: Box<dyn Routine>,
}

impl Case {
    fn new(
        id: impl Into<String>,
        throughput: Option<Throughput>,
        routine: impl Routine + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            throughput,
            routine: Box::new(routine),
        }
    }
}

/// What every group builds on: the scale, a fixture cache, a scratch
/// directory for state copies and the `quip-perf` binary that serves them
/// in processes of their own.
pub struct Context {
    scale: Scale,
    cache: FixtureCache,
    scratch: TempDir,
    quip_perf: Option<PathBuf>,
    /// The private cache of a test-scale run, removed with it.
    _cache: Option<TempDir>,
}

impl Context {
    /// A context whose fixtures come from the default cache at full scale
    /// and from a private temporary one at test scale, so that `cargo test`
    /// leaves nothing behind.
    pub fn new(scale: Scale) -> Result<Self, Error> {
        let guard = Guard::from_environment()?;
        let (root, private) = match scale {
            Scale::Full => (FixtureCache::default_root()?, None),
            Scale::Test => {
                let directory = tempfile::Builder::new()
                    .prefix("quip-micro-fixtures-")
                    .tempdir()?;
                (directory.path().to_path_buf(), Some(directory))
            }
        };
        let cache = FixtureCache::open(&root, guard.clone())?;
        let scratch = tempfile::Builder::new().prefix("quip-micro-").tempdir()?;
        guard.check_directory(scratch.path())?;
        Ok(Self {
            scale,
            cache,
            scratch,
            quip_perf: None,
            _cache: private,
        })
    }

    /// Names the `quip-perf` binary whose `__daemon` the groups start, as
    /// `CARGO_BIN_EXE_quip-perf` gives it to the benchmark target.
    pub fn with_quip_perf(mut self, quip_perf: impl Into<PathBuf>) -> Self {
        self.quip_perf = Some(quip_perf.into());
        self
    }

    pub fn scale(&self) -> Scale {
        self.scale
    }

    fn quip_perf(&self) -> Result<&Path, Error> {
        self.quip_perf
            .as_deref()
            .ok_or_else(|| Error::Fixture("no quip-perf binary to start daemons with".into()))
    }

    /// The fixture of `full` at full scale, of `tail` at test scale.
    fn fixture(&self, full: Profile) -> Result<Fixture, Error> {
        self.cache
            .fixture(self.scale.pick(Profile::Tail, full), DEFAULT_SEED)
    }

    /// A fresh copy of a fixture's state, named for the case that uses it.
    fn state(&self, fixture: &Fixture, name: &str) -> Result<PathBuf, Error> {
        fixture.copy_state(&self.scratch.path().join(name))
    }

    /// A path in the scratch directory, named for the case that uses it.
    fn scratch(&self, name: &str) -> PathBuf {
        self.scratch.path().join(name)
    }
}

/// The cases of `group`, set up and ready to run.
pub fn cases(group: &str, context: &Context) -> Result<Vec<Case>, Error> {
    match group {
        "projection" => projection::cases(context),
        "stream" => stream::cases(context),
        "mail" => mail::cases(context),
        "ipc" => ipc::cases(context),
        "store" => store::cases(context),
        "search" => search::cases(context),
        "tui" => tui::cases(context),
        _ => Err(Error::Generation(format!("no benchmark group {group:?}"))),
    }
}

/// Times `iterations` runs of `operation`.
fn timed(iterations: u64, mut operation: impl FnMut()) -> Duration {
    let start = Instant::now();
    for _ in 0..iterations {
        operation();
    }
    start.elapsed()
}

/// Times `iterations` runs of an asynchronous `operation` inside one
/// `block_on`, so the runtime's entry is not part of each run.
fn timed_async(
    runtime: &tokio::runtime::Runtime,
    iterations: u64,
    mut operation: impl AsyncFnMut(),
) -> Duration {
    runtime.block_on(async {
        let start = Instant::now();
        for _ in 0..iterations {
            operation().await;
        }
        start.elapsed()
    })
}

fn current_thread() -> Result<tokio::runtime::Runtime, Error> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_cargo_bench_measures_at_full_scale() {
        assert_eq!(Scale::from_args(["micro", "--bench"]), Scale::Full);
        assert_eq!(Scale::from_args(["micro", "--bench", "ipc"]), Scale::Full);
        for args in [
            &["micro"][..],
            &["micro", "--bench", "--test"],
            &["micro", "--test"],
            &["micro", "--list"],
        ] {
            assert_eq!(Scale::from_args(args), Scale::Test, "{args:?}");
        }
        assert_eq!(Scale::Test.pick(1, 2), 1);
        assert_eq!(Scale::Full.pick(1, 2), 2);
    }
}
