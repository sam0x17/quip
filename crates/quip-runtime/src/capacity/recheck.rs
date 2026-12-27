//! Evidence for scheduling a repeat Mac validation. Never grants capacity.

use super::{CapacityReceipt, RECEIPT_DIRECTORY, RESUME_LIFETIME_MS, profile_file_stem, records};
use crate::settings::filesystem::Directory;
use quip_types::TimestampMs;
use serde::{Deserialize, Serialize};
use std::{io, path::Path};

const MAX_BYTES: usize = 2048;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReserveMiss {
    schema_version: u32,
    probe_version: u32,
    model: String,
    original_run: String,
    measured_at_ms: TimestampMs,
    // Keep the original conditions when updating the receipt. Legacy
    // records came from automatic rechecks with a numeric breach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) budget_bytes: Option<u64>,
    #[serde(default)]
    pub(super) explicit_only: bool,
    pub(super) failed: u64,
    pub(super) passed: u64,
    profile: String,
    receipt: String,
}

fn name(model: &str) -> String {
    format!("recheck-{}.json", profile_file_stem("omlx", model))
}

fn read(state: &Path, model: &str) -> io::Result<Option<ReserveMiss>> {
    records::read_record(
        &state.join(RECEIPT_DIRECTORY),
        &name(model),
        MAX_BYTES,
        |r: &ReserveMiss| {
            r.validate()?;
            if r.model != model {
                return Err("Mac validation record belongs to another model");
            }
            Ok(())
        },
    )
}

/// Only retire recognized records belonging to the removed model.
pub(crate) fn removal_file(directory: &Directory, model: &str) -> Option<String> {
    let name = name(model);
    let bytes = directory.read(&name, MAX_BYTES).ok()??;
    let saved = records::decode_record(&bytes, ReserveMiss::validate).ok()?;
    (saved.model == model).then_some(name)
}

fn budget_with_reserve(report: &super::CapacityProbeReport, reserve: u8) -> Option<u64> {
    let total = report
        .host_facts
        .iter()
        .find(|f| f.name == "hw.memsize")?
        .value
        .parse()
        .ok()?;
    Some(super::probe::contract::budget_from_others(
        total,
        report.conditions.others_bytes?,
        reserve,
    ))
}

pub(super) fn recorded_budget(report: &super::CapacityProbeReport) -> Option<u64> {
    budget_with_reserve(report, report.conditions.os_reserve_percent?)
}

/// A disconnected or evicted worker also reports ReserveShort. Only a
/// recorded limit breach is a reason to repeat a smaller validation.
pub(super) fn breached_limit(report: &super::CapacityProbeReport, step: &super::ProbeStep) -> bool {
    use super::ProbeStepOutcome::{GuardRejected, ReserveShort};
    if !matches!(step.outcome, ReserveShort | GuardRejected) {
        return false;
    }
    if let (Some(estimated), Some(limit)) = (step.estimated_bytes, step.limit_bytes)
        && limit > 0
        && estimated > limit
    {
        return true;
    }
    let Some(peak) = step.peak_bytes else {
        return false;
    };
    let reserve = report
        .conditions
        .os_reserve_percent
        .unwrap_or(crate::settings::ManagedOmlxSettings::DEFAULT_OS_RESERVE_PERCENT);
    budget_with_reserve(report, reserve).is_some_and(|budget| budget > 0 && peak > budget)
}

impl ReserveMiss {
    fn validate(&self) -> Result<(), &'static str> {
        if !records::valid_receipt_digest(Some(&self.receipt)) {
            return Err("invalid Mac validation receipt");
        }
        self.validate_observation()
    }

    fn validate_observation(&self) -> Result<(), &'static str> {
        records::check_run_id(&self.original_run)?;
        if self.schema_version != 1
            || self.probe_version != super::probe::search::PROBE_VERSION
            || !records::valid_receipt_digest(Some(&self.profile))
            || self.passed == 0
            || self.failed <= self.passed
            || !self.passed.is_multiple_of(super::plan::GRANULARITY)
            || !self.failed.is_multiple_of(super::plan::GRANULARITY)
        {
            return Err("unexpected Mac validation record");
        }
        Ok(())
    }

    pub(super) fn observed(report: &super::CapacityProbeReport, failed: u64) -> Self {
        Self {
            schema_version: 1,
            probe_version: report.probe_version,
            model: report.profile.model.clone(),
            original_run: report.run_id.clone(),
            measured_at_ms: report.measured_at_ms,
            budget_bytes: recorded_budget(report),
            // A guard stop without numbers can guide an explicit search.
            // Carrying it through a pass cannot add evidence for Auto.
            explicit_only: !report.steps.iter().any(|step| {
                step.kind == super::ProbeStepKind::Validate
                    && step.context_tokens == Some(failed)
                    && breached_limit(report, step)
            }),
            failed,
            passed: report.decision.context_tokens,
            profile: report.profile.digest(),
            // Bind to the new receipt only after a fresh validation.
            receipt: String::new(),
        }
    }

    pub(super) fn load(state: &Path, receipt: &CapacityReceipt) -> Option<Self> {
        let saved = read(state, &receipt.profile.model).ok()??;
        (saved.receipt == receipt.digest()).then_some(saved)
    }

    pub(super) fn matches(&self, receipt: &CapacityReceipt, limit: u64, now: TimestampMs) -> bool {
        self.validate_observation().is_ok()
            && self.passed == receipt.context_tokens
            && self.failed <= limit
            && self.profile == receipt.profile.digest()
            && self.measured_at_ms <= receipt.measured_at_ms
            && now
                .checked_sub(self.measured_at_ms)
                .is_some_and(|age| age < RESUME_LIFETIME_MS)
    }

    /// Carry the original deadline through a successful recheck. An unreadable
    /// file might have been written by a newer version. Leave it in place.
    pub(super) fn remember(mut self, state: &Path, current: &CapacityReceipt) {
        if read(state, &self.model).is_err() {
            return;
        }
        self.receipt = current.digest();
        let _ = records::write_record(
            &state.join(RECEIPT_DIRECTORY),
            &name(&self.model),
            &self,
            MAX_BYTES,
            Self::validate,
        );
    }
}
