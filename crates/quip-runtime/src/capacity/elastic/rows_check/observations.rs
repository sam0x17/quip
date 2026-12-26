//! Diagnostic evidence from an explicit fixed-row run. The ordinary
//! receipt and the two rollback records remain the launch authority.

use super::*;
use crate::capacity::{CapacityProbeReport, ProbeStepKind, ProbeStepOutcome, fingerprint};

/// Keep the original results until the run has a final identity. The
/// burst and refill run back to back, without serialization in between.
pub(crate) struct MeasuredRows {
    pub(crate) check: Check,
    pub(super) half: Vec<Reply>,
    pub(super) full: Vec<Reply>,
    pub(super) after_burst: Vec<Reply>,
    pub(super) sequential: Vec<Reply>,
    pub(super) mixed: Option<Vec<Reply>>,
}

/// Fixed-row probe observations, including the live memory guard on the
/// second engine. A shorter request still occupies its entire fixed row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacRowObservations {
    kind: LayoutKind,
    alias: String,
    output_tokens: u32,
    base_method: String,
    base_digest: String,
    row_digest: String,
    run_digest: String,
    staged_bytes: u64,
    guard_bytes: u64,
    resident_bytes: u64,
    layout: Rows,
    budget_bytes: u64,
    store_ns_per_token: u64,
    half: Batch,
    full: Batch,
    after_burst: Batch,
    sequential: Batch,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mixed: Option<Batch>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LayoutKind {
    Fixed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    peak_bytes: u64,
    requests: Vec<RequestReading>,
}

/// The send offset is on a common batch clock. All other timings are
/// relative to that send. Preserve sub-millisecond text overlap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestReading {
    window: u64,
    counted: u64,
    confirmed: u64,
    generated: u64,
    recalled: bool,
    complete: bool,
    sent_ns: u64,
    first_token_ns: u64,
    first_text_ns: u64,
    last_text_ns: u64,
    elapsed_ns: u64,
}

impl RequestReading {
    fn capture(row: &Reply) -> Option<Self> {
        let answer = &row.answer;
        let nanos = |t: Duration| u64::try_from(t.as_nanos()).ok();
        Some(Self {
            window: row.window,
            counted: answer.counted_tokens,
            confirmed: answer.prompt_tokens?,
            generated: answer.output_tokens?,
            recalled: answer.recalled,
            complete: answer.complete,
            sent_ns: nanos(row.sent)?,
            first_token_ns: nanos(answer.first_token?)?,
            first_text_ns: nanos(row.first_text)?,
            last_text_ns: nanos(row.last_text)?,
            elapsed_ns: nanos(answer.elapsed)?,
        })
    }

    fn replay(&self) -> Reply {
        Reply {
            window: self.window,
            sent: Duration::from_nanos(self.sent_ns),
            first_text: Duration::from_nanos(self.first_text_ns),
            last_text: Duration::from_nanos(self.last_text_ns),
            answer: Answer {
                recalled: self.recalled,
                complete: self.complete,
                counted_tokens: self.counted,
                prompt_tokens: Some(self.confirmed),
                output_tokens: Some(self.generated),
                first_token: Some(Duration::from_nanos(self.first_token_ns)),
                elapsed: Duration::from_nanos(self.elapsed_ns),
            },
        }
    }
}

impl Batch {
    fn capture(answers: &[Reply], peak_bytes: u64) -> Option<Self> {
        Some(Self {
            peak_bytes,
            requests: answers
                .iter()
                .map(RequestReading::capture)
                .collect::<Option<_>>()?,
        })
    }

    fn replies(&self) -> Vec<Reply> {
        self.requests.iter().map(RequestReading::replay).collect()
    }

    fn duration_ns(&self) -> Option<u64> {
        self.requests.iter().try_fold(0_u64, |latest, r| {
            Some(latest.max(r.sent_ns.checked_add(r.elapsed_ns)?))
        })
    }

    fn uniform(&self, window: u64) -> Result<Sample, &'static str> {
        Sample::from_answers(window, &self.replies(), self.peak_bytes).map_err(|_| INVALID)
    }
}

fn run_digest(report: &CapacityProbeReport) -> String {
    crate::capacity::digest(&[
        "fixed-mac-observations-v1",
        &report.run_id,
        &report.probe_version.to_string(),
        &report.build,
        &fingerprint(&report.host_facts),
        &report.decision.output_tokens.to_string(),
    ])
}

impl MeasuredRows {
    pub(crate) fn observations(
        &self,
        report: &CapacityProbeReport,
        base: &CapacityReceipt,
        resident_bytes: u64,
        guard_bytes: u64,
        staged_bytes: u64,
    ) -> Option<MacRowObservations> {
        let check = &self.check;
        let catalog = quip_models::catalog::catalog_entry(&base.profile.model)?;
        let rows = MacRowObservations {
            kind: LayoutKind::Fixed,
            alias: catalog.mac_profile.model_alias.into(),
            output_tokens: crate::engine::omlx::output_tokens(
                catalog.mac_profile.max_output_tokens,
                u32::try_from(check.rows.window).ok()?,
            ),
            base_method: base.method.clone(),
            base_digest: base.digest(),
            row_digest: check.rows.receipt(base).ok()?.digest(),
            run_digest: run_digest(report),
            staged_bytes,
            guard_bytes,
            resident_bytes,
            layout: check.rows,
            budget_bytes: check.budget_bytes,
            store_ns_per_token: check.store_ns_per_token,
            half: Batch::capture(&self.half, check.half.peak_bytes)?,
            full: Batch::capture(&self.full, check.full.peak_bytes)?,
            after_burst: Batch::capture(&self.after_burst, check.after_burst.peak_bytes)?,
            sequential: Batch::capture(&self.sequential, check.sequential.peak_bytes)?,
            mixed: match (&self.mixed, &check.mixed) {
                (None, None) => None,
                (Some(answers), Some(mixed)) => Some(Batch::capture(answers, mixed.peak_bytes)?),
                _ => return None,
            },
        };
        (rows.replay(base).ok()? == *check).then_some(rows)
    }
}

impl MacRowObservations {
    fn replay(&self, base: &CapacityReceipt) -> Result<Check, &'static str> {
        // Preserve the independently calculated host budget in the
        // record. The lowest live guard can only restrict that budget.
        let limit = self.budget_bytes.min(self.guard_bytes);
        if !(1..=limit).contains(&self.resident_bytes)
            || [&self.half, &self.full, &self.after_burst, &self.sequential]
                .into_iter()
                .chain(self.mixed.iter())
                .any(|batch| !(1..=limit).contains(&batch.peak_bytes))
        {
            return Err(INVALID);
        }
        let layout = Rows::new(self.layout.count, self.layout.window)?;
        if (layout.window > super::super::AGENT_WINDOW) != self.mixed.is_some() {
            return Err(INVALID);
        }
        let mixed = self
            .mixed
            .as_ref()
            .map(|batch| {
                Mixed::measure(
                    layout,
                    self.budget_bytes,
                    &base.profile,
                    base.context_tokens,
                    &batch.replies(),
                    batch.peak_bytes,
                )
                .map_err(|_| INVALID)
            })
            .transpose()?;
        Ok(Check {
            rows: layout,
            budget_bytes: self.budget_bytes,
            store_ns_per_token: self.store_ns_per_token,
            full: self.full.uniform(layout.window)?,
            half: self.half.uniform(layout.window)?,
            after_burst: self.after_burst.uniform(layout.window)?,
            sequential: self.sequential.uniform(layout.window)?,
            mixed,
        })
    }

    pub(crate) fn validate(&self, report: &CapacityProbeReport) -> Result<(), &'static str> {
        let decision = &report.decision;
        let profile = &quip_models::catalog::catalog_entry(&report.profile.model)
            .ok_or(STALE)?
            .mac_profile;
        let window = self.layout.window.try_into().map_err(|_| INVALID)?;
        // The ordinary search selects its largest pass, even if a later
        // attempt to step up failed.
        let selected = report
            .steps
            .iter()
            .filter(|step| {
                step.kind == ProbeStepKind::Validate && step.outcome == ProbeStepOutcome::Passed
            })
            .max_by_key(|step| step.context_tokens)
            .ok_or(INVALID)?;
        // Requests overlap within each batch. Batches run consecutively.
        // Round down once to match the whole probe's millisecond clock.
        let rows_ns = [&self.half, &self.full, &self.after_burst, &self.sequential]
            .into_iter()
            .chain(self.mixed.iter())
            .try_fold(0_u64, |sum, batch| sum.checked_add(batch.duration_ns()?))
            .ok_or(INVALID)?;
        if !report.facts_match_profile()
            || decision.instances != 1
            || decision.parallel != 1
            || decision.ple_ssd_offload
            || rows_ns / 1_000_000 > report.duration_ms
            || selected.context_tokens != Some(decision.context_tokens)
            || !sized_for(
                decision.context_tokens,
                selected.prompt_tokens.ok_or(INVALID)?,
            )
            || self.run_digest != run_digest(report)
            || self.alias != profile.model_alias
            || self.output_tokens
                != crate::engine::omlx::output_tokens(profile.max_output_tokens, window)
            || !(1..=self.staged_bytes).contains(&self.guard_bytes)
            || !(1..=self.staged_bytes).contains(&self.budget_bytes)
        {
            return Err(INVALID);
        }
        // Profiles with a recorded memory size can also reconstruct
        // both ceilings. Other applications may leave less than the
        // configured share. The second engine's own guard can differ.
        if let Some(memory) = report
            .host_facts
            .iter()
            .find(|fact| fact.name == "hw.memsize")
        {
            let bytes = memory.value.parse().map_err(|_| INVALID)?;
            let reserve = report.conditions.os_reserve_percent.ok_or(INVALID)?;
            let others = report.conditions.others_bytes.ok_or(INVALID)?;
            if self.staged_bytes
                != crate::capacity::plan::instances::mac_budget_with_reserve(bytes, reserve)
                || self.budget_bytes
                    != crate::capacity::probe::contract::budget_from_others(bytes, others, reserve)
            {
                return Err(INVALID);
            }
        }
        let base = CapacityReceipt::new(
            report.profile.clone(),
            decision.context_tokens,
            report.measured_at_ms,
            self.base_method.clone(),
        );
        base.validate()?;
        let check = self.replay(&base)?;
        let receipt = check.rows.receipt(&base)?;
        if receipt.digest() != self.row_digest {
            return Err(STALE);
        }
        Record {
            schema_version: if check.mixed.is_some() { 2 } else { 1 },
            base_digest: self.base_digest.clone(),
            receipt,
            check,
        }
        .validate(&base)
    }
}
