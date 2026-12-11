//! Automatic re-probe policy (design section 6.5).
//!
//! Under `[capacity] auto_probe = "idle"` the daemon starts a probe with
//! `start = Idle` once every condition holds:
//!
//! - the managed engine's receipt is missing, stale or unreadable;
//! - no turn, summary or model request has run for [`AUTO_PROBE_IDLE`];
//! - the engine is not inhibited by `quip engine stop`;
//! - no probe was deferred within [`AUTO_PROBE_BACKOFF_MS`];
//! - no automatic probe started within [`AUTO_PROBE_BACKOFF_MS`], whatever
//!   it ended with, so a probe that fails is not repeated every idle
//!   period.
//!
//! The start gate itself runs inside the probe once production stops, as
//! for any probe; an automatic probe also needs the weights in the page
//! cache, so it never causes a cold load. A gate that fails ends the run
//! `Deferred`, which holds the next automatic attempt for a day.
//!
//! `capacity/auto-probe.json` names the last automatic run, so a daemon
//! restart keeps the backoff and clients can say the run was automatic.

use super::{
    RECEIPT_DIRECTORY, ReceiptLookup,
    records::{CAPACITY_RECORD_SCHEMA_VERSION, ProbePhase, ProbeRun, read_record, write_record},
};
use quip_types::{AutoProbe, TimestampMs};
use serde::{Deserialize, Serialize};
use std::{io, path::Path, time::Duration};

/// How long the daemon must have been idle before an automatic probe.
pub const AUTO_PROBE_IDLE: Duration = Duration::from_secs(10 * 60);
/// How long a deferral or an automatic attempt holds the next automatic
/// probe.
pub const AUTO_PROBE_BACKOFF_MS: u64 = 24 * 60 * 60 * 1000;
const AUTO_PROBE_FILE: &str = "auto-probe.json";
const MAX_AUTO_PROBE_BYTES: usize = 4 * 1024;

/// `capacity/auto-probe.json`: the last probe the daemon started by
/// itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoProbeRecord {
    pub schema_version: u32,
    pub run_id: String,
    pub backend: String,
    pub model: String,
    pub started_at_ms: TimestampMs,
}

impl AutoProbeRecord {
    pub fn new(run_id: &str, backend: &str, model: &str, started_at_ms: TimestampMs) -> Self {
        Self {
            schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
            run_id: run_id.to_owned(),
            backend: backend.to_owned(),
            model: model.to_owned(),
            started_at_ms,
        }
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != CAPACITY_RECORD_SCHEMA_VERSION {
            return Err("unsupported automatic probe record schema");
        }
        if self.run_id.is_empty()
            || self.run_id.len() > 64
            || self.backend.is_empty()
            || self.model.is_empty()
        {
            return Err("automatic probe record is malformed");
        }
        Ok(())
    }
}

pub fn read_auto_probe(state_dir: &Path) -> io::Result<Option<AutoProbeRecord>> {
    read_record(
        &state_dir.join(RECEIPT_DIRECTORY),
        AUTO_PROBE_FILE,
        MAX_AUTO_PROBE_BYTES,
        AutoProbeRecord::validate,
    )
}

pub fn write_auto_probe(state_dir: &Path, record: &AutoProbeRecord) -> io::Result<()> {
    write_record(
        &state_dir.join(RECEIPT_DIRECTORY),
        AUTO_PROBE_FILE,
        record,
        MAX_AUTO_PROBE_BYTES,
        AutoProbeRecord::validate,
    )
}

/// Why the daemon does not start an automatic probe now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoProbeSkip {
    /// `auto_probe` is `prompt` or `off`, or no engine is managed.
    NotIdleMode,
    /// The engine has no capacity profile on this host.
    Unsupported,
    /// `quip engine stop` released the engine.
    Inhibited,
    /// The receipt applies, or is a measurement below the minimum that a
    /// new probe would only repeat.
    Measured,
    /// A probe was deferred within the backoff.
    RecentDeferral,
    /// An automatic probe started within the backoff.
    RecentAttempt,
}

/// What the policy reads.
pub struct AutoProbeInputs<'a> {
    pub mode: AutoProbe,
    pub inhibited: bool,
    pub lookup: &'a ReceiptLookup,
    /// `capacity/probe-run.json`.
    pub last_run: Option<&'a ProbeRun>,
    /// `capacity/auto-probe.json`, or the daemon's own memory of it when
    /// the file could not be written.
    pub last_automatic: Option<TimestampMs>,
    pub now: TimestampMs,
}

/// Whether the daemon, idle for [`AUTO_PROBE_IDLE`], starts an automatic
/// probe now.
pub fn auto_probe_due(inputs: &AutoProbeInputs<'_>) -> Result<(), AutoProbeSkip> {
    let recent = |at: TimestampMs| at <= inputs.now && inputs.now - at < AUTO_PROBE_BACKOFF_MS;
    if inputs.mode != AutoProbe::Idle {
        return Err(AutoProbeSkip::NotIdleMode);
    }
    if inputs.inhibited {
        return Err(AutoProbeSkip::Inhibited);
    }
    if matches!(
        inputs.lookup,
        ReceiptLookup::Matched(_) | ReceiptLookup::BelowMinimum(_)
    ) {
        return Err(AutoProbeSkip::Measured);
    }
    if inputs
        .last_run
        .is_some_and(|run| run.phase == ProbePhase::Deferred && recent(run.updated_at_ms))
    {
        return Err(AutoProbeSkip::RecentDeferral);
    }
    if inputs.last_automatic.is_some_and(recent) {
        return Err(AutoProbeSkip::RecentAttempt);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
