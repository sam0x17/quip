//! Job records at `<state>/model-registry/jobs/<id>.json`: schema 1,
//! owner-only, bounded, written atomically through the settings directory
//! helper. Older builds ignore the directory, so it affects no rollback.

use crate::settings::{SettingsError, SettingsResult, filesystem::Directory};
use quip_types::{CommandId, ModelJob, ModelJobId};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
};

/// The version of a job record. A record of another version is left alone
/// and not listed.
pub const JOB_SCHEMA_VERSION: u32 = 1;
/// A record is far smaller; a larger file is not one.
const MAX_JOB_BYTES: usize = 64 * 1024;
/// Request IDs a record remembers, newest last.
pub(super) const MAX_COMMAND_IDS: usize = 16;

/// The jobs directory under a state directory.
pub fn jobs_directory(state: &Path) -> PathBuf {
    state.join("model-registry").join("jobs")
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JobRecord {
    pub(super) schema_version: u32,
    /// The requests answered with this job, so a repeated one gets it again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) command_ids: Vec<CommandId>,
    /// Keep a retry bound to its location across queue waits and restarts.
    /// Older daemons reject unfamiliar record fields, so a rollback cannot
    /// resume this job without checking its destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) retry_destination: Option<PathBuf>,
    pub(super) job: ModelJob,
}

impl JobRecord {
    pub(super) fn new(job: ModelJob, command_id: CommandId) -> Self {
        Self {
            schema_version: JOB_SCHEMA_VERSION,
            command_ids: vec![command_id],
            retry_destination: None,
            job,
        }
    }
}

/// The open jobs directory.
pub(super) struct JobStore {
    directory: Directory,
    /// Tests make every write fail while it is set.
    #[cfg(test)]
    pub(super) fail_writes: std::sync::atomic::AtomicBool,
}

impl JobStore {
    /// Open the jobs directory under `state`, creating it private.
    pub(super) fn open(state: &Path) -> SettingsResult<Self> {
        Ok(Self {
            directory: Directory::create(&jobs_directory(state))?,
            #[cfg(test)]
            fail_writes: Default::default(),
        })
    }

    /// Every record of this schema, and a line for each file that is not
    /// one. Nothing is changed or removed.
    pub(super) fn load(&self) -> (Vec<JobRecord>, Vec<String>) {
        read_records(&self.directory)
    }

    pub(super) fn save(&self, record: &JobRecord) -> SettingsResult<()> {
        #[cfg(test)]
        if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(SettingsError::Io(io::Error::other(
                "injected write failure",
            )));
        }
        let bytes = serde_json::to_vec_pretty(record)
            .map_err(|_| SettingsError::Invalid("a model job could not be encoded"))?;
        if bytes.len() > MAX_JOB_BYTES {
            return Err(SettingsError::Invalid("a model job record is too large"));
        }
        self.directory
            .write(&file_name(record.job.id), &bytes, || Ok(()))
    }

    pub(super) fn remove(&self, id: ModelJobId) -> SettingsResult<()> {
        match self.directory.remove(&file_name(id), || Ok(())) {
            Err(SettingsError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

fn file_name(id: ModelJobId) -> String {
    format!("{id}.json")
}

fn read_records(directory: &Directory) -> (Vec<JobRecord>, Vec<String>) {
    let mut records = Vec::new();
    let mut problems = Vec::new();
    let entries = match std::fs::read_dir(directory.path()) {
        Ok(entries) => entries,
        Err(error) => {
            problems.push(format!("the jobs directory cannot be read: {error}"));
            return (records, problems);
        }
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| {
            name.strip_suffix(".json")
                .is_some_and(|id| id.parse::<ModelJobId>().is_ok())
        })
        .collect();
    names.sort();
    for name in names {
        let bytes = match directory.read(&name, MAX_JOB_BYTES) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => continue,
            Err(error) => {
                problems.push(format!("{name} cannot be read: {error}"));
                continue;
            }
        };
        let version = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|value| value.get("schema_version")?.as_u64());
        if version != Some(u64::from(JOB_SCHEMA_VERSION)) {
            problems.push(format!(
                "{name} is not a schema {JOB_SCHEMA_VERSION} job record and is left alone"
            ));
            continue;
        }
        match serde_json::from_slice::<JobRecord>(&bytes) {
            Ok(record) if name == file_name(record.job.id) => records.push(record),
            Ok(_) => problems.push(format!("{name} names another job")),
            Err(error) => problems.push(format!("{name} is not a job record: {error}")),
        }
    }
    (records, problems)
}

/// The jobs recorded under `state`, oldest first, for `quip model jobs`
/// while the service is not running. Reads only; no directory is created.
pub fn read_jobs(state: &Path) -> io::Result<Vec<ModelJob>> {
    let directory = match Directory::open(&jobs_directory(state)) {
        Ok(Some(directory)) => directory,
        Ok(None) => return Ok(Vec::new()),
        Err(SettingsError::Io(error)) => return Err(error),
        Err(error) => return Err(io::Error::other(error.to_string())),
    };
    let mut jobs: Vec<ModelJob> = read_records(&directory)
        .0
        .into_iter()
        .map(|record| record.job)
        .collect();
    jobs.sort_by_key(|job| job.created_at);
    Ok(jobs)
}
