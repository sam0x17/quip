//! A Mac rows check is separate from the single-request receipt. The
//! ordinary engine can always use that receipt if the check is absent,
//! stale or unusable. The dedicated 1M generation uses neither rows nor
//! their shorter window.

use super::{CapacityPlan, CopySpec, KvCache, Layout, Memory, Role};
use crate::{
    capacity::{
        CapacityReceipt, ReceiptLookup,
        records::{read_record, write_record},
        short_digest,
    },
    engine::{
        omlx::capacity_preset_digest,
        pool::{MacCopy, Plan},
    },
};
use serde::{Deserialize, Serialize};
use std::{io, path::Path, time::Duration};

pub(crate) const STEPS: u32 = 5;
const MAX_BYTES: usize = 16 * 1024;
const MAX_HOLD: Duration = Duration::from_secs(120);
const STORE_FIXED: Duration = Duration::from_secs(2);
const MIN_NS_PER_TOKEN: u64 = 1_000_000_000u64.div_ceil(32_768);
const INVALID: &str = "the Mac rows check is incomplete or invalid";
const MISSING: &str = "the Mac rows check needs an explicit full probe";
const STALE: &str = "the Mac rows check does not match this receipt and plan";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rows {
    pub(crate) count: u8,
    pub(crate) window: u64,
}

impl Rows {
    pub(crate) fn new(count: u8, window: u64) -> Result<Self, &'static str> {
        if !(2..=16).contains(&count) {
            return Err("capacity.plan requires 2 to 16 sequences");
        }
        if !window.is_power_of_two() || !(16_384..=262_144).contains(&window) {
            return Err(
                "capacity.plan.window_tokens must be 16384, 32768, 65536, 131072 or 262144",
            );
        }
        Ok(Self { count, window })
    }

    fn copy(self) -> MacCopy {
        // Price the old half-rung and the fixed cost of every live row
        // using the same conservative oQ8e costs as the evaluator.
        MacCopy {
            sequences: self.count.into(),
            window: self.window,
            weights: 0,
            bytes_per_token: 47_207,
            attention_bytes_per_token: 20_480,
            bytes_per_row: 66_165_146,
            store_fixed: Duration::ZERO,
            store_per_token: Duration::ZERO,
        }
    }

    /// The receipt already checked this exact fixed layout. Give the
    /// ledger only that much context memory, never the single-chat
    /// receipt's remaining headroom. The shared writer owns the hold.
    pub(crate) fn pool(self) -> Plan {
        let copy = self.copy();
        let bytes = copy.charge(copy.sequences, copy.window, true);
        Plan::Mac {
            bytes: u64::try_from(bytes).expect("bounded Mac rows"),
            copies: vec![copy],
        }
    }

    pub(crate) fn fits(self, tokens: u64) -> bool {
        let copy = self.copy();
        let usable = tokens.saturating_sub(1024 + tokens.div_ceil(50));
        copy.charge(copy.sequences, self.window, true)
            <= u128::from(usable) * u128::from(copy.bytes_per_token)
    }

    fn receipt(self, base: &CapacityReceipt) -> Result<CapacityReceipt, &'static str> {
        let mut profile = base.profile.clone();
        if profile.backend != "omlx"
            || profile.ple_ssd_offload
            || profile.instances != 1
            || !self.fits(base.context_tokens)
        {
            return Err("one resident copy needs more measured room for these Mac rows");
        }
        let mut entry = *quip_models::catalog::catalog_entry(&profile.model).ok_or(STALE)?;
        let plan = CapacityPlan {
            copies: vec![CopySpec {
                memory: Memory::Resident,
                sequences: self.count,
                staged_sequences: self.count,
                layout: Layout::Shared,
                kv_cache: KvCache::F16,
                devices: None,
                role: Role::Any,
                on_demand: false,
                pool_tokens: None,
            }],
            sub_agents: None,
        };
        let load_digest = plan.load_digest(&profile);
        entry.mac_profile.inference_slots = self.count.into();
        let preset = capacity_preset_digest(&entry);
        let (revision, _) = profile
            .backend_revision
            .rsplit_once(" preset:")
            .ok_or(STALE)?;
        profile.backend_revision = format!(
            "{revision} preset:{} plan:{}",
            short_digest(&preset),
            short_digest(&load_digest)
        );
        Ok(CapacityReceipt::new(
            profile,
            self.window,
            base.measured_at_ms,
            format!("validated {} simultaneous Mac rows", self.count),
        ))
    }

    pub(crate) fn resolve(
        self,
        state: &Path,
        lookup: &ReceiptLookup,
        others: bool,
    ) -> Result<CheckedRows, &'static str> {
        if others {
            return Err("another installed model shares the server-wide scheduler");
        }
        let ReceiptLookup::Matched(base) = lookup else {
            return Err(MISSING);
        };
        let checked = self.receipt(base)?;
        let (_, record) = saved(state, base).ok_or(MISSING)?;
        if record.receipt != checked || record.check.rows != self {
            return Err(STALE);
        }
        Ok(CheckedRows {
            rows: self,
            receipt: checked,
            hold: record.check.hold(),
        })
    }
}

pub(crate) struct CheckedRows {
    pub(crate) rows: Rows,
    pub(crate) receipt: CapacityReceipt,
    pub(crate) hold: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema_version: u32,
    base_digest: String,
    receipt: CapacityReceipt,
    check: Check,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Check {
    rows: Rows,
    budget_bytes: u64,
    full: Sample,
    half: Sample,
    after_burst: Sample,
    sequential: Sample,
    store_ns_per_token: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sample {
    count: u8,
    peak_bytes: u64,
    shortest_prompt: u64,
    aggregate_milli_tokens_per_second: u64,
    first_token_ms: u64,
}

// One file for the active check and one for the candidate. A cancellation,
// failed launch or daemon restart can restore the previous receipt without
// losing its evidence. Repeated failures always reuse the candidate slot.
fn names(model: &str) -> [String; 2] {
    let stem = crate::capacity::profile_file_stem("omlx", model);
    [format!("rows-{stem}-0.json"), format!("rows-{stem}-1.json")]
}

fn saved(state: &Path, base: &CapacityReceipt) -> Option<(usize, Record)> {
    names(&base.profile.model)
        .iter()
        .enumerate()
        .find_map(|(index, name)| {
            let record =
                read_record::<Record>(&state.join("capacity"), name, MAX_BYTES, |record| {
                    record.validate(base)
                })
                .ok()??;
            Some((index, record))
        })
}

/// A derived receipt is evidence of a launch only for the base that
/// authorized its rows and the same model, profile and context.
pub(crate) fn applied_to(
    state: &Path,
    base: &CapacityReceipt,
    applied: &crate::capacity::AppliedCapacity,
) -> bool {
    base.profile.backend == "omlx"
        && applied.backend == base.profile.backend
        && applied.model == base.profile.model
        && applied.instances == 1
        && saved(state, base).is_some_and(|(_, record)| {
            applied.context_tokens == record.receipt.context_tokens
                && applied.receipt_digest.as_deref() == Some(record.receipt.digest().as_str())
        })
}

pub(crate) fn removal_files(
    directory: &crate::settings::filesystem::Directory,
    model: &str,
) -> Vec<String> {
    names(model)
        .into_iter()
        .filter(|name| {
            let Ok(Some(bytes)) = directory.read(name, MAX_BYTES) else {
                return false;
            };
            let Ok(record) = crate::capacity::records::decode_record::<Record>(&bytes, |_| Ok(()))
            else {
                return false;
            };
            record.schema_version == 1
                && record.receipt.profile.backend == "omlx"
                && record.receipt.profile.model == model
        })
        .collect()
}

impl Record {
    fn validate(&self, base: &CapacityReceipt) -> Result<(), &'static str> {
        let check = &self.check;
        let rows = Rows::new(check.rows.count, check.rows.window)?;
        if self.schema_version != 1
            || self.base_digest != base.digest()
            || self.receipt != rows.receipt(base)?
        {
            return Err(STALE);
        }
        for (sample, count) in [
            (&check.full, rows.count),
            (&check.half, rows.count / 2),
            (&check.after_burst, 1),
            (&check.sequential, 1),
        ] {
            if sample.count != count
                || !(1..=check.budget_bytes).contains(&sample.peak_bytes)
                || sample.aggregate_milli_tokens_per_second == 0
                || sample.first_token_ms == 0
                || !(rows.window - 1088..=rows.window - 1024).contains(&sample.shortest_prompt)
            {
                return Err(INVALID);
            }
        }
        if check.store_ns_per_token != check.store_bound() || check.hold() > MAX_HOLD {
            return Err(INVALID);
        }
        Ok(())
    }
}

/// A variable window uses the ledger's own writer delay. Check the floor
/// for short requests and the upper bound at the longest routable window.
/// Fixed rows keep their separate writer and recorded hold.
pub(super) fn bounded_store(copy: &MacCopy) -> bool {
    copy.store_fixed >= STORE_FIXED
        && copy.store_per_token >= Duration::from_nanos(MIN_NS_PER_TOKEN)
        && copy.store_time(copy.window) <= MAX_HOLD
}

impl Check {
    // oMLX exposes no store counter. Retain the conservative floor and
    // charge any observed delay after the burst in full to every row.
    fn store_bound(&self) -> u64 {
        let delay = self
            .after_burst
            .first_token_ms
            .saturating_sub(self.sequential.first_token_ms);
        MIN_NS_PER_TOKEN.max(delay.saturating_mul(1_000_000).div_ceil(self.rows.window))
    }

    fn hold(&self) -> Duration {
        STORE_FIXED.saturating_add(Duration::from_nanos(
            self.store_ns_per_token.saturating_mul(self.rows.window),
        ))
    }

    pub(crate) fn save(&self, state: &Path, base: &CapacityReceipt) -> io::Result<()> {
        let record = Record {
            schema_version: 1,
            base_digest: base.digest(),
            receipt: self.rows.receipt(base).map_err(io::Error::other)?,
            check: self.clone(),
        };
        let prior = crate::capacity::current_receipt(state, &base.profile)
            .and_then(|receipt| saved(state, &receipt));
        let slot = match prior {
            Some((_, previous)) if previous.base_digest == record.base_digest => {
                if previous == record {
                    return Ok(());
                }
                return Err(io::Error::other(
                    "a different Mac rows check already uses this receipt",
                ));
            }
            Some((index, _)) => 1 - index,
            None => 0,
        };
        write_record(
            &state.join("capacity"),
            &names(&base.profile.model)[slot],
            &record,
            MAX_BYTES,
            |record| record.validate(base),
        )
    }
}

use crate::capacity::probe::{
    Answer, Calibration, MacContract, MacSample, MacWatch, Markers, MeasureContext, Oracle,
    ProbeSampler, PromptObserver, PromptUpdate, RecallPrompt, RecallSpec, StepProgress,
    measure::{End, Stepped, Stepper},
    search::VALIDATION_MARGIN_TOKENS,
};
use crate::engine::omlx::OmlxOracle;
use std::time::Instant;

fn failed() -> End {
    End::Failed("The Mac rows check could not verify overlapping replies and safe memory use. The previous limits stay in place.".into())
}

async fn guarded<S: ProbeSampler<Sample = MacSample> + 'static, T>(
    stepper: &Stepper<S>,
    budget_bytes: u64,
    work: impl Future<Output = Result<T, End>>,
) -> Result<(T, u64), End> {
    let mut watch = MacWatch::new(MacContract { budget_bytes }, stepper.sample().await);
    match stepper.step(&mut watch, work).await {
        Stepped::Done(result) => {
            let peak = watch.peak().ok_or_else(failed)?.bytes;
            if peak > budget_bytes {
                return Err(failed());
            }
            Ok((result?, peak))
        }
        Stepped::Cancelled => Err(End::Cancelled),
        Stepped::Aborted { .. } => Err(failed()),
        Stepped::OutOfTime => Err(End::OutOfTime),
    }
}

impl Rows {
    pub(crate) async fn check<S: ProbeSampler<Sample = MacSample> + 'static>(
        self,
        (oracle, mut spec): (OmlxOracle, RecallSpec),
        stepper: &Stepper<S>,
        cx: &mut MeasureContext<'_>,
        budget_bytes: u64,
        previous_steps: u32,
    ) -> Result<Check, End> {
        let count = self.count;
        let progress = |cx: &mut MeasureContext<'_>, step: u32, detail| {
            cx.recorder.progress(StepProgress {
                step: previous_steps + step,
                steps: previous_steps + STEPS,
                detail,
                ..Default::default()
            });
        };
        progress(cx, 1, "Preparing independent Mac row prompts".into());
        // Size all prompts before the first batch so another full request
        // can follow the burst without a token-counting round trip.
        let (mut prompts, _) = guarded(stepper, budget_bytes, async {
            let calibration = Calibration::measure(oracle.provider(), &spec)
                .await
                .map_err(|_| failed())?;
            let mut prompts = Vec::new();
            for _ in 0..(count + count / 2 + 2) {
                spec.seed = spec.seed.wrapping_add(1);
                let markers = Markers::random().map_err(|_| failed())?;
                let prompt = RecallPrompt::build(
                    oracle.provider(),
                    &spec,
                    &calibration,
                    markers,
                    self.window - VALIDATION_MARGIN_TOKENS,
                )
                .await
                .map_err(|_| failed())?;
                prompts.push(prompt);
            }
            Ok(prompts)
        })
        .await?;
        let sequential = vec![prompts.pop().ok_or_else(failed)?];
        let after_burst = vec![prompts.pop().ok_or_else(failed)?];
        let half = prompts.split_off(count.into());
        progress(
            cx,
            2,
            format!("Checking {} simultaneous Mac requests", count / 2),
        );
        let half = batch(
            &oracle,
            half,
            stepper,
            budget_bytes,
            cx.recorder.prompt_observer(),
        )
        .await?;
        progress(cx, 3, format!("Checking {count} simultaneous Mac requests"));
        let full = batch(
            &oracle,
            prompts,
            stepper,
            budget_bytes,
            cx.recorder.prompt_observer(),
        )
        .await?;
        progress(
            cx,
            4,
            "Checking a full request immediately after the burst".into(),
        );
        let after_burst = batch(
            &oracle,
            after_burst,
            stepper,
            budget_bytes,
            cx.recorder.prompt_observer(),
        )
        .await?;
        progress(cx, 5, "Checking consecutive full requests".into());
        let sequential = batch(
            &oracle,
            sequential,
            stepper,
            budget_bytes,
            cx.recorder.prompt_observer(),
        )
        .await?;
        let mut check = Check {
            rows: self,
            budget_bytes,
            full,
            half,
            after_burst,
            sequential,
            store_ns_per_token: 0,
        };
        check.store_ns_per_token = check.store_bound();
        Ok(check)
    }
}

async fn batch<S: ProbeSampler<Sample = MacSample> + 'static>(
    oracle: &OmlxOracle,
    mut prompts: Vec<RecallPrompt>,
    stepper: &Stepper<S>,
    budget_bytes: u64,
    observer: Option<PromptObserver>,
) -> Result<Sample, End> {
    if let Some(report) = observer {
        observe_batch(&mut prompts, report);
    }
    let (answers, peak) = guarded(stepper, budget_bytes, async {
        // Dropping the set cancels every request on a resource abort.
        let mut requests = tokio::task::JoinSet::new();
        let start = Instant::now();
        for prompt in prompts {
            let mut oracle = oracle.clone();
            requests.spawn(async move {
                let sent = start.elapsed();
                let answer = oracle.ask(&prompt).await.map_err(|_| failed())?;
                Ok((sent, answer))
            });
        }
        let mut answers = Vec::new();
        while let Some(reply) = requests.join_next().await {
            answers.push(reply.map_err(|_| failed())??);
        }
        Ok(answers)
    })
    .await?;
    Sample::from_answers(&answers, peak)
}

/// Sum independent counters against one wall clock. Reporting individual
/// rows would jump backwards as the streams interleave.
fn observe_batch(prompts: &mut [RecallPrompt], report: PromptObserver) {
    use std::sync::{Arc, Mutex};
    let counts = prompts
        .iter()
        .map(|prompt| quip_models::PromptProgress {
            total: prompt.counted_tokens(),
            processed: 0,
            cache: 0,
            time_ms: 0,
        })
        .collect::<Vec<_>>();
    let counts = Arc::new(Mutex::new(counts));
    let start = Instant::now();
    for (index, prompt) in prompts.iter_mut().enumerate() {
        let counts = counts.clone();
        let report = report.clone();
        prompt.observer = Some(Arc::new(move |update| {
            let mut current = counts.lock().expect("Mac row progress");
            match update {
                PromptUpdate::Reading(row) => {
                    if row.total != current[index].total || row.processed < current[index].processed
                    {
                        return;
                    }
                    current[index] = row;
                }
                PromptUpdate::Reply => current[index].processed = current[index].total,
            }
            let combined = quip_models::PromptProgress {
                total: current.iter().map(|row| row.total).sum(),
                processed: current.iter().map(|row| row.processed).sum(),
                cache: current.iter().map(|row| row.cache).sum(),
                time_ms: start.elapsed().as_millis() as u64,
            };
            if combined.total > combined.processed {
                report(PromptUpdate::Reading(combined));
            } else {
                report(PromptUpdate::Reply);
            }
        }));
    }
}

impl Sample {
    fn from_answers(answers: &[(Duration, Answer)], peak_bytes: u64) -> Result<Self, End> {
        let mut earliest = Duration::MAX;
        let mut last_first = Duration::ZERO;
        let mut first_end = Duration::MAX;
        let mut latest = Duration::ZERO;
        let mut shortest_prompt = u64::MAX;
        let mut decoded = 0u64;
        for (sent, answer) in answers {
            if !answer.passed() {
                return Err(failed());
            }
            let first = *sent + answer.first_token.ok_or_else(failed)?;
            let end = *sent + answer.elapsed;
            earliest = earliest.min(first);
            last_first = last_first.max(first);
            first_end = first_end.min(end);
            latest = latest.max(end);
            shortest_prompt = shortest_prompt.min(answer.counted_tokens);
            decoded = decoded
                .checked_add(answer.output_tokens.filter(|&n| n > 1).ok_or_else(failed)? - 1)
                .ok_or_else(failed)?;
        }
        // Queued or serialized requests do not demonstrate safe overlap.
        if answers.is_empty()
            || last_first >= first_end
            || latest - first_end > Duration::from_secs(2)
        {
            return Err(failed());
        }
        let aggregate_milli_tokens_per_second =
            (decoded as f64 * 1000.0 / (latest - earliest).as_secs_f64()) as u64;
        Ok(Self {
            count: answers.len() as u8,
            peak_bytes,
            shortest_prompt,
            aggregate_milli_tokens_per_second,
            first_token_ms: last_first.as_millis().try_into().map_err(|_| failed())?,
        })
    }
}

impl crate::capacity::CapacityTarget {
    /// Resolve an explicit pin for file-only status readers. The daemon
    /// repeats the check with the actual aliases it will stage.
    pub fn mac_rows(
        &self,
        settings: &crate::settings::Settings,
        state: &Path,
        config: &Path,
        lookup: &ReceiptLookup,
    ) -> Option<Result<(u8, CapacityReceipt), &'static str>> {
        let rows = settings
            .capacity
            .plan
            .as_ref()?
            .validate_rows(&settings.execution)
            .ok()?;
        let others = crate::engine::omlx::installed_models(settings, config, &self.profile.model);
        Some(
            rows.resolve(state, lookup, !others.is_empty())
                .map(|checked| (rows.count, checked.receipt)),
        )
    }
}

#[cfg(test)]
pub(crate) fn save_fixture(state: &Path, base: &CapacityReceipt) {
    tests::check().save(state, base).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::{CapacityProfile, read_receipt, write_receipt};
    use std::{fs, os::unix::fs::PermissionsExt};

    fn base() -> CapacityReceipt {
        let profile = CapacityProfile {
            host: "sample-host".into(),
            backend: "omlx".into(),
            backend_revision: "0.8.5 env preset:57e043fb".into(),
            model: quip_models::catalog::DEFAULT_MODEL_ID.into(),
            weights: "sample@revision".into(),
            instances: 1,
            ple_ssd_offload: false,
        };
        CapacityReceipt::new(profile, 729_088, 10, "validation")
    }

    fn reply(sent: u64, first: u64) -> (Duration, Answer) {
        (
            Duration::from_millis(sent),
            Answer {
                recalled: true,
                complete: true,
                prompt_tokens: Some(130_048),
                counted_tokens: 130_048,
                output_tokens: Some(251),
                first_token: Some(Duration::from_millis(first)),
                elapsed: Duration::from_millis(first + 2000),
            },
        )
    }

    pub(super) fn check() -> Check {
        let run = |n, first| Sample::from_answers(&vec![reply(0, first); n], 64000).unwrap();
        let mut check = Check {
            rows: Rows::new(4, 131_072).unwrap(),
            budget_bytes: 66000,
            full: run(4, 1000),
            half: run(2, 1000),
            after_burst: run(1, 6100),
            sequential: run(1, 1000),
            store_ns_per_token: 0,
        };
        check.store_ns_per_token = check.store_bound();
        check
    }

    #[test]
    fn a_private_check_is_bound_to_the_base_receipt_host_rows_and_window() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path();
        let base = base();
        let lookup = ReceiptLookup::Matched(base.clone());
        write_receipt(state, &base).unwrap();
        let check = check();
        let rows = check.rows;
        assert!(rows.resolve(state, &lookup, false).is_err());
        check.save(state, &base).unwrap();
        let path = state.join("capacity").join(&names(&base.profile.model)[0]);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(read_receipt(state, &base.profile), lookup);
        let checked = rows.resolve(state, &lookup, false).unwrap();
        assert_eq!(checked.receipt.context_tokens, 131_072);
        assert!(
            checked
                .receipt
                .profile
                .backend_revision
                .contains("preset:8a2b39e4 plan:")
        );
        assert!(checked.hold >= Duration::from_millis(7100));
        assert!(rows.resolve(state, &lookup, true).is_err());
        assert!(rows.resolve(state, &ReceiptLookup::Missing, false).is_err());
        assert!(
            Rows::new(2, 131_072)
                .unwrap()
                .resolve(state, &lookup, false)
                .is_err()
        );
        assert!(
            Rows::new(4, 65_536)
                .unwrap()
                .resolve(state, &lookup, false)
                .is_err()
        );
        {
            let mut other = base.clone();
            other.measured_at_ms += 1;
            assert!(
                rows.resolve(state, &ReceiptLookup::Matched(other.clone()), false)
                    .is_err()
            );
            other.measured_at_ms = base.measured_at_ms;
            other.profile.host = "other".into();
            assert!(
                rows.resolve(state, &ReceiptLookup::Matched(other), false)
                    .is_err()
            );
        }
        let bytes = fs::read(&path).unwrap();
        for field in ["schema_version", "check", "base_digest", "receipt"] {
            let mut record: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            record[field] = serde_json::json!(2);
            fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
            assert!(rows.resolve(state, &lookup, false).is_err());
        }
        fs::write(&path, vec![b' '; MAX_BYTES + 1]).unwrap();
        assert!(rows.resolve(state, &lookup, false).is_err());
    }

    #[test]
    fn failed_or_cancelled_rechecks_keep_the_last_applied_rows() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path();
        let base = base();
        let check = check();
        check.save(state, &base).unwrap();
        write_receipt(state, &base).unwrap();
        let mut current = base.clone();
        for round in 1..=6 {
            let mut next = base.clone();
            next.measured_at_ms += round;
            check.save(state, &next).unwrap();
            // A crash here leaves the old receipt in place. A failed
            // launch or cancellation puts it back before restart.
            assert!(
                check
                    .rows
                    .resolve(state, &read_receipt(state, &current.profile), false)
                    .is_ok()
            );
            write_receipt(state, &next).unwrap();
            assert!(
                check
                    .rows
                    .resolve(state, &read_receipt(state, &next.profile), false)
                    .is_ok()
            );
            if round % 3 == 0 {
                current = next;
            } else {
                write_receipt(state, &current).unwrap();
            }
        }
        assert!(
            check
                .rows
                .resolve(state, &read_receipt(state, &current.profile), false)
                .is_ok()
        );
    }

    #[test]
    fn rows_retire_with_their_own_model_and_keep_only_two_files() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path();
        let mut receipt = base();
        for time in 1..=4 {
            receipt.measured_at_ms = time;
            check().save(state, &receipt).unwrap();
            write_receipt(state, &receipt).unwrap();
        }
        let directory = crate::settings::filesystem::Directory::open(&state.join("capacity"))
            .unwrap()
            .unwrap();
        assert_eq!(
            removal_files(&directory, &receipt.profile.model),
            names(&receipt.profile.model)
        );
        assert!(removal_files(&directory, "unrelated").is_empty());
        // Two rows checks, the ordinary receipt and the shared writer lock.
        let [first, second] = names(&receipt.profile.model);
        let mut files: Vec<_> = fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        files.sort();
        let mut expected = [
            first,
            second,
            crate::capacity::receipt_name(&receipt.profile),
            "receipts.lock".to_owned(),
        ];
        expected.sort();
        assert_eq!(files, expected);
    }

    #[test]
    fn every_row_must_fit_and_all_checks_must_pass() {
        for (n, w) in [(8, 65_536), (4, 131_072), (2, 262_144)] {
            let rows = Rows::new(n, w).unwrap();
            assert!(rows.fits(729_088));
            assert!(!rows.fits(u64::from(n) * w));
        }
        let root = tempfile::tempdir().unwrap();
        for defect in 0..6 {
            let mut check = check();
            match defect {
                0 => check.half.count = 1,
                1 => check.full.peak_bytes += 10000,
                2 => check.after_burst.shortest_prompt = 1,
                3 => check.sequential.aggregate_milli_tokens_per_second = 0,
                4 => check.store_ns_per_token = 0,
                _ => check.after_burst.first_token_ms = u64::MAX,
            }
            assert!(check.save(root.path(), &base()).is_err());
            assert!(!root.path().join("capacity").exists());
        }
    }

    #[test]
    fn a_consistent_fixed_row_rate_must_still_keep_the_hold_under_the_limit() {
        for (delay, accepted) in [(117_999, true), (118_001, false)] {
            let root = tempfile::tempdir().unwrap();
            let mut check = check();
            check.after_burst.first_token_ms = check.sequential.first_token_ms + delay;
            check.store_ns_per_token = check.store_bound();
            let base = base();
            assert_eq!(check.save(root.path(), &base).is_ok(), accepted);
            let lookup = ReceiptLookup::Matched(base);
            let resolved = check.rows.resolve(root.path(), &lookup, false);
            assert_eq!(resolved.is_ok(), accepted);
        }
    }

    #[test]
    fn serialized_requests_or_failed_recall_are_not_evidence_of_overlap() {
        assert!(Sample::from_answers(&[reply(0, 10), reply(3000, 10)], 32).is_err());
        let mut missed = reply(0, 20);
        missed.1.recalled = false;
        assert!(Sample::from_answers(&[reply(0, 10), missed], 32).is_err());
        let sample = Sample::from_answers(&[reply(0, 10), reply(0, 10)], 32).unwrap();
        assert_eq!(sample.aggregate_milli_tokens_per_second, 250_000);
    }
}
