//! The worker VRAM of the last full load of each launch preset and context.
//!
//! After a load the placement check classifies as full, the engine records
//! the worker's VRAM and the GPU's free memory beside the engine lease. The
//! record is keyed by the context size and a digest of everything else that
//! changes the worker's allocations: the backend build, the GPU and its
//! driver, and the launch preset without `ctx-size` and `predict`. A later
//! load of the same preset and context is checked against it, so a worker
//! that holds clearly less VRAM than the last full load is caught even when
//! the other placement signals are missing. The record is a measurement, not
//! a prediction; with none, nothing is compared.
//!
//! Only this engine's lease holder writes the file. A file from a newer
//! format is left untouched, and an unreadable one is replaced.

#[cfg(test)]
mod tests;

use crate::settings::filesystem::Directory;
use quip_types::TimestampMs;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::Mutex,
};

pub(super) const RECORDS_FILE: &str = "vram-loads.json";
const VERSION: u32 = 1;
const MAX_RECORDS: usize = 16;
const MAX_FILE_BYTES: usize = 64 * 1024;

/// What the GPU showed after one full load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FullLoad {
    /// The worker's own VRAM, as the driver attributes it to its process.
    pub worker_mib: u64,
    /// Free GPU memory with the worker loaded.
    pub free_after_mib: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordsFile {
    version: u32,
    loads: Vec<Record>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    preset: String,
    context_tokens: u32,
    worker_mib: u64,
    free_after_mib: u64,
    recorded_at_ms: TimestampMs,
}

enum Stored {
    Missing,
    Current(Vec<Record>),
    /// A newer format, which this build must not overwrite.
    Newer,
}

/// The last full load of one preset and context, read once when the engine
/// starts and replaced after each full load.
pub(super) struct ExpectedVram {
    directory: PathBuf,
    preset: String,
    context_tokens: u32,
    last: Mutex<Option<FullLoad>>,
}

impl ExpectedVram {
    /// `directory` is the private engine lease directory.
    pub fn open(directory: &Path, preset: String, context_tokens: u32) -> Self {
        let last = match read(directory) {
            Stored::Current(records) => records
                .iter()
                .find(|record| record.preset == preset && record.context_tokens == context_tokens)
                .map(|record| FullLoad {
                    worker_mib: record.worker_mib,
                    free_after_mib: record.free_after_mib,
                }),
            Stored::Missing | Stored::Newer => None,
        };
        Self {
            directory: directory.to_owned(),
            preset,
            context_tokens,
            last: Mutex::new(last),
        }
    }

    pub fn last(&self) -> Option<FullLoad> {
        *self.last.lock().expect("expected VRAM mutex")
    }

    /// Replace the record after a full load. A failed write keeps the new
    /// value for this engine and is reported in the service log.
    pub async fn record(&self, load: FullLoad) {
        if self.last.lock().expect("expected VRAM mutex").replace(load) == Some(load) {
            return;
        }
        let directory = self.directory.clone();
        let record = Record {
            preset: self.preset.clone(),
            context_tokens: self.context_tokens,
            worker_mib: load.worker_mib,
            free_after_mib: load.free_after_mib,
            recorded_at_ms: crate::now_ms(),
        };
        let written = tokio::task::spawn_blocking(move || write(&directory, record)).await;
        if let Ok(Err(error)) | Err(error) = written.map_err(|error| error.to_string()) {
            eprintln!("quip: could not record the llama.cpp worker's GPU memory: {error}");
        }
    }
}

fn read(directory: &Path) -> Stored {
    let Ok(Some(directory)) = Directory::open(directory) else {
        return Stored::Missing;
    };
    let Ok(Some(bytes)) = directory.read(RECORDS_FILE, MAX_FILE_BYTES) else {
        return Stored::Missing;
    };
    #[derive(Deserialize)]
    struct Version {
        version: u32,
    }
    match serde_json::from_slice::<Version>(&bytes) {
        Ok(Version { version }) if version > VERSION => Stored::Newer,
        _ => serde_json::from_slice::<RecordsFile>(&bytes)
            .ok()
            .filter(|file| file.version == VERSION)
            .map_or(Stored::Missing, |file| Stored::Current(file.loads)),
    }
}

fn write(directory: &Path, record: Record) -> Result<(), String> {
    let mut loads = match read(directory) {
        Stored::Current(loads) => loads,
        Stored::Missing => Vec::new(),
        Stored::Newer => return Ok(()),
    };
    loads
        .retain(|old| (&old.preset, old.context_tokens) != (&record.preset, record.context_tokens));
    loads.insert(0, record);
    loads.sort_by_key(|load| std::cmp::Reverse(load.recorded_at_ms));
    loads.truncate(MAX_RECORDS);
    let bytes = serde_json::to_vec(&RecordsFile {
        version: VERSION,
        loads,
    })
    .map_err(|error| error.to_string())?;
    let directory = Directory::open(directory)
        .map_err(|error| error.to_string())?
        .ok_or("the engine lease directory is missing")?;
    directory
        .write(RECORDS_FILE, &bytes, || Ok(()))
        .map_err(|error| error.to_string())
}

/// A hex SHA-256 digest of the parts, each followed by a NUL byte.
pub(super) fn digest(parts: &[&str]) -> String {
    let mut digest = Sha256::new();
    for part in parts {
        digest.update(part.as_bytes());
        digest.update(b"\0");
    }
    let mut text = String::with_capacity(64);
    for byte in digest.finalize() {
        let _ = write!(text, "{byte:02x}");
    }
    text
}
