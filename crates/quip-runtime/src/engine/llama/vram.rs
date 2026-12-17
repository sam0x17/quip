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
//! A launch split across several GPUs records each GPU's worker VRAM and
//! free memory as its own record of the same format, keyed
//! `{preset}#cuda{k}` for the GPU at CUDA index `k` and written with one
//! timestamp, so a build that reads only one GPU's records keeps them as
//! presets it never matches. The split's last full load is used only when
//! every GPU's record is there with the same timestamp.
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

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
pub(super) type Writers = std::sync::Arc<WriteOrder>;

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
pub(super) struct WriteOrder {
    _lease: std::fs::File,
    next: std::sync::atomic::AtomicU64,
    last: tokio::sync::Mutex<std::collections::BTreeMap<(String, u32), u64>>,
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
impl WriteOrder {
    pub(super) fn new(lease: std::fs::File) -> Writers {
        std::sync::Arc::new(Self {
            _lease: lease,
            next: Default::default(),
            last: Default::default(),
        })
    }

    // Number measurements before starting a blocking task. Those tasks
    // may run in reverse order, even within one wall-clock millisecond.
    fn sequence(&self) -> u64 {
        self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    fn commit(&self, sequence: u64, directory: &Path, records: Vec<Record>) -> Result<(), String> {
        let keys = records
            .iter()
            .map(|r| (r.preset.clone(), r.context_tokens))
            .collect::<Vec<_>>();
        let mut last = self.last.blocking_lock();
        if keys
            .iter()
            .any(|key| last.get(key).is_some_and(|&seen| seen >= sequence))
        {
            return Ok(());
        }
        write(directory, records)?;
        for key in keys {
            last.insert(key, sequence);
        }
        Ok(())
    }
}

/// The last full load of one preset and context on each GPU of the launch,
/// read once when the engine starts and replaced after each full load.
pub(super) struct ExpectedVram {
    directory: PathBuf,
    /// The record key of each GPU, in CUDA order.
    keys: Vec<String>,
    context_tokens: u32,
    last: Mutex<Option<Vec<FullLoad>>>,
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    writers: std::sync::OnceLock<std::sync::Weak<WriteOrder>>,
}

impl ExpectedVram {
    /// `directory` is the private engine lease directory, and the launch
    /// uses `gpus` GPUs.
    pub fn open(directory: &Path, preset: String, context_tokens: u32, gpus: usize) -> Self {
        let keys = keys(&preset, gpus);
        let last = match read(directory) {
            Stored::Current(records) => group(&records, &keys, context_tokens),
            Stored::Missing | Stored::Newer => None,
        };
        Self {
            directory: directory.to_owned(),
            keys,
            context_tokens,
            last: Mutex::new(last),
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            writers: Default::default(),
        }
    }

    // Keep a lease only during the write. Retained references to an old
    // endpoint must neither hold a generation open nor write after it ends.
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn share_writes(&self, writers: &Writers) {
        assert!(self.writers.set(std::sync::Arc::downgrade(writers)).is_ok());
    }

    /// The last full load on each GPU, in CUDA order.
    pub fn last(&self) -> Option<Vec<FullLoad>> {
        self.last.lock().expect("expected VRAM mutex").clone()
    }

    /// Replace the records after a full load, given for each GPU in CUDA
    /// order; a load that does not cover every GPU is not recorded. A
    /// failed write keeps the new value for this engine and is reported in
    /// the service log.
    pub async fn record(&self, loads: Vec<FullLoad>) {
        if loads.len() != self.keys.len() {
            return;
        }
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        let shared = self.writers.get().is_some();
        #[cfg(not(all(test, target_os = "linux", target_arch = "x86_64")))]
        let shared = false;
        let records = {
            let mut last = self.last.lock().expect("expected VRAM mutex");
            // A retired member may still have a different sample waiting
            // to be written. Even an unchanged reading must supersede it.
            if !shared && last.as_ref() == Some(&loads) {
                return;
            }
            let recorded_at_ms = crate::now_ms();
            let records = self
                .keys
                .iter()
                .zip(&loads)
                .map(|(preset, load)| Record {
                    preset: preset.clone(),
                    context_tokens: self.context_tokens,
                    worker_mib: load.worker_mib,
                    free_after_mib: load.free_after_mib,
                    recorded_at_ms,
                })
                .collect();
            *last = Some(loads);
            records
        };
        let directory = self.directory.clone();
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        let writers = match self.writers.get() {
            Some(group) => match group.upgrade() {
                Some(lock) => Some((lock.sequence(), lock)),
                None => return,
            },
            None => None,
        };
        let written = tokio::task::spawn_blocking(move || {
            // The caller can be cancelled during a cold load. The writer
            // owns the shared lock through the whole read and replacement.
            #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
            if let Some((sequence, writers)) = writers {
                return writers.commit(sequence, &directory, records);
            }
            write(&directory, records)
        })
        .await;
        if let Ok(Err(error)) | Err(error) = written.map_err(|error| error.to_string()) {
            eprintln!("quip: could not record the llama.cpp worker's GPU memory: {error}");
        }
    }
}

/// The record key of each of `gpus` GPUs: the preset itself on one GPU, and
/// `{preset}#cuda{k}` for each GPU of a split. A digest never holds `#`.
fn keys(preset: &str, gpus: usize) -> Vec<String> {
    if gpus <= 1 {
        return vec![preset.to_owned()];
    }
    (0..gpus).map(|k| format!("{preset}#cuda{k}")).collect()
}

/// The full load `records` hold for every key at `context_tokens`, when
/// each key has a record and all were written together.
fn group(records: &[Record], keys: &[String], context_tokens: u32) -> Option<Vec<FullLoad>> {
    let found: Vec<&Record> = keys
        .iter()
        .map(|key| {
            records
                .iter()
                .find(|record| &record.preset == key && record.context_tokens == context_tokens)
        })
        .collect::<Option<_>>()?;
    let first = found.first()?.recorded_at_ms;
    found
        .iter()
        .all(|record| record.recorded_at_ms == first)
        .then(|| {
            found
                .iter()
                .map(|record| FullLoad {
                    worker_mib: record.worker_mib,
                    free_after_mib: record.free_after_mib,
                })
                .collect()
        })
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

/// Replace the records of the same presets and contexts as `records`,
/// written together, keeping the most recent [`MAX_RECORDS`].
fn write(directory: &Path, records: Vec<Record>) -> Result<(), String> {
    let mut loads = match read(directory) {
        Stored::Current(loads) => loads,
        Stored::Missing => Vec::new(),
        Stored::Newer => return Ok(()),
    };
    loads.retain(|old| {
        !records
            .iter()
            .any(|new| (&old.preset, old.context_tokens) == (&new.preset, new.context_tokens))
    });
    loads.splice(0..0, records);
    // A stable sort keeps the records written together side by side.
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
