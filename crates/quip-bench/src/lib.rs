//! Quip's performance harness.
//!
//! [`synth`] generates deterministic synthetic histories from a profile and a
//! seed, [`fixtures`] builds them into cached journals through the real
//! command path, and [`guard`] keeps every path the harness touches away from
//! live installations. [`stats`] summarizes samples and compares them with
//! accepted baselines, [`hostinfo`] describes the host and its qualification,
//! and [`report`] writes, redacts and publishes the results.
//! [`fake_backend`] serves scripted model responses with harness-owned
//! timestamps, and [`proxy`] records the same timestamps between a live run's
//! daemon and a real engine. [`metrics`] measures the memory and CPU time of
//! the processes a scenario runs, and [`micro`] holds the microbenchmark
//! groups the `micro` criterion target runs. [`daemon`] serves fixture
//! copies, and [`alloc`] counts what a client allocates against one.
//! [`scenarios`] runs the real `quip` daemon and terminal client under a
//! pseudo-terminal and waits for what [`screen`] reads on Quip's screen, for
//! `quip-perf smoke` and `run`; its traced pass reads their performance
//! traces through [`trace_read`]. This crate is a workspace
//! harness: it is never published, and product crates may use it only as a
//! path-only development dependency.

pub mod alloc;
pub mod daemon;
pub mod fake_backend;
pub mod fixtures;
pub mod guard;
pub mod hostinfo;
pub mod metrics;
pub mod micro;
pub mod proxy;
pub mod report;
pub mod scenarios;
pub mod screen;
pub mod stats;
pub mod synth;
pub mod trace_read;

use std::fmt;

/// Everything the harness can fail with.
#[derive(Debug)]
pub enum Error {
    Store(quip_store::StoreError),
    Runtime(quip_runtime::RuntimeError),
    Io(std::io::Error),
    Json(serde_json::Error),
    /// A profile or plan the generator cannot produce.
    Generation(String),
    /// A path the guard keeps the harness away from.
    Refused(String),
    /// A fixture that cannot be built or used.
    Fixture(String),
    /// A report or baseline that cannot be read, written or accepted.
    Report(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Store(error) => write!(f, "journal: {error}"),
            Error::Runtime(error) => write!(f, "runtime: {error}"),
            Error::Io(error) => write!(f, "I/O: {error}"),
            Error::Json(error) => write!(f, "JSON: {error}"),
            Error::Generation(message) => write!(f, "generation: {message}"),
            Error::Refused(message) => write!(f, "refused: {message}"),
            Error::Fixture(message) => write!(f, "fixture: {message}"),
            Error::Report(message) => write!(f, "report: {message}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Store(error) => Some(error),
            Error::Runtime(error) => Some(error),
            Error::Io(error) => Some(error),
            Error::Json(error) => Some(error),
            Error::Generation(_) | Error::Refused(_) | Error::Fixture(_) | Error::Report(_) => None,
        }
    }
}

impl From<quip_store::StoreError> for Error {
    fn from(error: quip_store::StoreError) -> Self {
        Error::Store(error)
    }
}

impl From<quip_runtime::RuntimeError> for Error {
    fn from(error: quip_runtime::RuntimeError) -> Self {
        Error::Runtime(error)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Error::Io(error)
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Error::Json(error)
    }
}
