//! A Mac rows check is separate from the single-request receipt. The
//! ordinary engine can always use that receipt if the check is absent,
//! stale or unusable. The dedicated 1M generation uses neither rows nor
//! their shorter window.

mod observations;
pub use observations::MacRowObservations;
pub(crate) use observations::MeasuredRows;

use super::{CapacityPlan, CopySpec, KvCache, Layout, Memory, Role};
use crate::{
    capacity::{
        CapacityReceipt, ReceiptLookup,
        records::{RecordBytes, decode_record, read_record_bytes, write_record},
        short_digest,
    },
    engine::{
        omlx::capacity_preset_digest,
        pool::{MacCopy, Plan},
    },
};
use serde::{Deserialize, Serialize};
use std::{io, path::Path, time::Duration};

/// Only the explicit fixed launch can run these checks. Shorter pins
/// cannot exercise a long request beside a normal agent request.
pub(crate) fn steps(window: u64) -> u32 {
    5 + u32::from(window > super::AGENT_WINDOW)
}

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

    fn copy(self, model: &str) -> MacCopy {
        use quip_models::catalog::{MUSE_FAMILY, NANO_FAMILY, catalog_entry};

        // Charge the growing KV cache once more for the old half-rung.
        // The other layers use bounded state on each live row.
        let (bytes_per_token, attention_bytes_per_token, bytes_per_row) =
            match catalog_entry(model).map(|entry| entry.family) {
                Some(MUSE_FAMILY | NANO_FAMILY) => {
                    let cost = crate::capacity::plan::InstanceCost::mac_estimate(model);
                    // Allow 128 MiB for Muse's 78 MiB of rotating caches or
                    // Nano's recurrent state, convolution and draft buffers.
                    (
                        cost.bytes_per_token,
                        cost.bytes_per_token / 2,
                        128 * super::MIB,
                    )
                }
                // Preserve the existing oQ8e calibration and row receipts.
                _ => (47_207, 20_480, 66_165_146),
            };
        MacCopy {
            sequences: self.count.into(),
            staged_sequences: self.count.into(),
            window: self.window,
            weights: 0,
            bytes_per_token,
            attention_bytes_per_token,
            bytes_per_row,
            store_fixed: Duration::ZERO,
            store_per_token: Duration::ZERO,
        }
    }

    /// The receipt already checked this exact fixed layout. Give the
    /// ledger only that much context memory, never the single-chat
    /// receipt's remaining headroom. The shared writer owns the hold.
    pub(crate) fn pool(self, model: &str) -> Plan {
        let copy = self.copy(model);
        let bytes = copy.charge(copy.sequences, copy.window, true);
        Plan::Mac {
            bytes: u64::try_from(bytes).expect("bounded Mac rows"),
            copies: vec![copy],
        }
    }

    pub(crate) fn fits(self, model: &str, tokens: u64) -> bool {
        let copy = self.copy(model);
        let usable = tokens.saturating_sub(1024 + tokens.div_ceil(50));
        copy.charge(copy.sequences, self.window, true)
            <= u128::from(usable) * u128::from(copy.bytes_per_token)
    }

    fn receipt(self, base: &CapacityReceipt) -> Result<CapacityReceipt, &'static str> {
        let mut profile = base.profile.clone();
        if profile.backend != "omlx"
            || profile.ple_ssd_offload
            || profile.instances != 1
            || !self.fits(&profile.model, base.context_tokens)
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mixed: Option<Mixed>,
}

/// Supplementary evidence within a fixed launch. The common interval
/// refers to visible text across all rows, on one batch clock. Only
/// recalled prompts with confirmed backend counts reach this record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Mixed {
    allocation: String,
    peak_bytes: u64,
    prompts: Vec<MixedPrompt>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MixedPrompt {
    window: u64,
    tokens: u64,
    first_text: Duration,
    last_text: Duration,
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

// Old or malformed records cannot authorize a plan. Keep I/O errors
// distinct so a writer never guesses which slot is safe to replace.
fn matching_records(
    state: &Path,
    base: &CapacityReceipt,
) -> impl Iterator<Item = io::Result<(usize, Record)>> {
    names(&base.profile.model)
        .into_iter()
        .enumerate()
        .filter_map(move |(index, name)| {
            let bytes = match read_record_bytes(&state.join("capacity"), &name, MAX_BYTES) {
                Ok(RecordBytes::Read(bytes)) => bytes,
                Ok(RecordBytes::Missing | RecordBytes::Oversize) => return None,
                Err(error) => return Some(Err(error)),
            };
            let record = decode_record::<Record>(&bytes, |record| record.validate(base)).ok()?;
            Some(Ok((index, record)))
        })
}

fn saved(state: &Path, base: &CapacityReceipt) -> Option<(usize, Record)> {
    matching_records(state, base).find_map(Result::ok)
}

/// Only offer the exact window and concurrency recorded for this base.
pub(crate) fn verified_rows(state: &Path, base: &CapacityReceipt) -> Option<Rows> {
    saved(state, base).map(|(_, record)| record.check.rows)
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
            matches!(record.schema_version, 1 | 2)
                && record.receipt.profile.backend == "omlx"
                && record.receipt.profile.model == model
        })
        .collect()
}

impl Record {
    fn validate(&self, base: &CapacityReceipt) -> Result<(), &'static str> {
        let check = &self.check;
        let rows = Rows::new(check.rows.count, check.rows.window)?;
        match (self.schema_version, &check.mixed) {
            (1, None) => {}
            (2, Some(batch)) => {
                batch.validate(rows, check.budget_bytes, &base.profile, base.context_tokens)?;
            }
            _ => return Err(INVALID),
        }
        if self.base_digest != base.digest() || self.receipt != rows.receipt(base)? {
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
                || !sized_for(rows.window, sample.shortest_prompt)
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
            schema_version: if self.mixed.is_some() { 2 } else { 1 },
            base_digest: base.digest(),
            receipt: self.rows.receipt(base).map_err(io::Error::other)?,
            check: self.clone(),
        };
        let prior = match crate::capacity::read_receipt(state, &base.profile) {
            ReceiptLookup::Matched(receipt)
            | ReceiptLookup::BelowMinimum(receipt)
            | ReceiptLookup::Stale { receipt, .. } => {
                matching_records(state, &receipt).next().transpose()?
            }
            ReceiptLookup::Missing => None,
            ReceiptLookup::Invalid(_) => {
                return Err(io::Error::other(
                    "cannot verify the active Mac capacity receipt",
                ));
            }
        };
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
    Abort, Answer, Calibration, MacContract, MacSample, MacWatch, Markers, MeasureContext, Oracle,
    ProbeSampler, PromptObserver, PromptUpdate, RECALL_OUTPUT_TOKENS, RecallPrompt, RecallSpec,
    SIZING_WINDOW_TOKENS, StepProgress,
    contract::Reading,
    mac_abort,
    measure::{End, StepWatch, Stepped, Stepper},
    sample::{Neighbor, Peak, PeakSource},
    search::VALIDATION_MARGIN_TOKENS,
};
use crate::engine::omlx::{OmlxOracle, RowGuard};
use std::time::Instant;

fn failed() -> End {
    End::Failed("The Mac rows check could not verify overlapping replies and safe memory use. The previous limits stay in place.".into())
}

fn sized_for(window: u64, counted: u64) -> bool {
    window
        .checked_sub(VALIDATION_MARGIN_TOKENS)
        .is_some_and(|target| {
            counted != 0
                && (target.saturating_sub(SIZING_WINDOW_TOKENS)..=target).contains(&counted)
        })
}

/// One dedicated process from its first load sample through final
/// inventory. The ordinary probe contributes only the host budget.
pub(crate) struct RowLoad {
    pub(crate) resident_bytes: u64,
    watch: Box<RowWatch>,
}

impl RowLoad {
    pub(crate) fn guard(&self) -> &RowGuard {
        &self.watch.guard
    }
}

/// Keep one pressure baseline and high-water mark across warmup and
/// every batch. The individual step peaks still belong to their batch.
pub(crate) struct RowWatch {
    initial: MacSample,
    guard: RowGuard,
    high: Peak,
    contract: MacContract,
    step: MacWatch,
    baseline_abort: Option<Abort>,
}

impl RowWatch {
    pub(crate) fn new(initial: MacSample, budget_bytes: u64, staged_bytes: u64) -> Self {
        let contract = MacContract { budget_bytes };
        let mut watch = Self {
            step: MacWatch::new(contract, initial.clone()),
            initial: initial.clone(),
            guard: RowGuard::new(staged_bytes, staged_bytes),
            high: Peak {
                bytes: 0,
                source: PeakSource::Sampled,
            },
            contract,
            baseline_abort: None,
        };
        watch.baseline_abort = watch.check(&initial);
        watch
    }

    pub(crate) fn peak_bytes(&self) -> u64 {
        self.high.bytes
    }

    pub(crate) fn loaded(self, guard_bytes: Option<u64>) -> Result<RowLoad, End> {
        // The load oracle reports the lowest guard reading across warmup.
        // Check even peaks which have subsided by the time it returns.
        self.guard.observe(guard_bytes).map_err(|_| End::Failed(
            "The Mac rows probe could not verify the memory guard. The previous limits stay in place.".into()
        ))?;
        if self.high.bytes > self.limit() {
            return Err(End::Failed(
                "The Mac rows load exceeded its memory guard or probe budget. The previous limits stay in place.".into()
            ));
        }
        // The strict watch verified every reading, including the final
        // one, so this cannot fall back to a footprint from before load.
        let resident_bytes = self.step.summary().footprint.ok_or_else(failed)?.end;
        Ok(RowLoad {
            resident_bytes,
            watch: Box::new(self),
        })
    }

    fn next_batch(&mut self, sample: MacSample) {
        self.baseline_abort = self.check(&sample);
        self.step = MacWatch::new(self.contract, sample);
    }

    // A single missed reading invalidates this check, even if the next
    // reading succeeds. Ordinary single-request probes keep their grace.
    fn check(&mut self, sample: &MacSample) -> Option<Abort> {
        if sample.engine.is_none()
            || sample.engine != self.initial.engine
            || sample.footprint.is_none_or(|f| f.current_bytes == 0)
        {
            return Some(Abort::Unreadable(Reading::Footprint));
        }
        if sample.free_percent.is_none_or(|percent| percent > 100) {
            return Some(Abort::Unreadable(Reading::FreeLevel));
        }
        if sample.swap_used_bytes.is_none() {
            return Some(Abort::Unreadable(Reading::Swap));
        }
        if sample.neighbor == Neighbor::Unreadable {
            return Some(Abort::Unreadable(Reading::Neighbor));
        }
        // The lifetime counter can also rise in between two steps.
        let footprint = sample.footprint?;
        if footprint.current_bytes > self.high.bytes {
            self.high = Peak {
                bytes: footprint.current_bytes,
                source: PeakSource::Sampled,
            };
        }
        if let Some(bytes) = footprint.lifetime_max_bytes
            && bytes > self.high.bytes
        {
            self.high = Peak {
                bytes,
                source: PeakSource::LifetimeMaximum,
            };
        }
        mac_abort(
            &MacContract {
                budget_bytes: self.limit(),
            },
            &self.initial,
            Some(self.high),
            std::slice::from_ref(sample),
        )
    }

    fn limit(&self) -> u64 {
        self.contract.budget_bytes.min(self.guard.minimum())
    }
}

impl StepWatch for RowWatch {
    type Sample = MacSample;

    fn current_abort(&mut self) -> Option<Abort> {
        self.baseline_abort
            .clone()
            .or_else(|| StepWatch::current_abort(&mut self.step))
    }

    fn observe(&mut self, sample: MacSample) -> Option<Abort> {
        let abort = self.check(&sample);
        let step_abort = self.step.observe(sample);
        // A missing reading must still fail the check when the same
        // sample shows low free memory and could otherwise cause a retry.
        abort.or(step_abort)
    }

    fn cancelled(&mut self, at: Duration) {
        self.step.cancelled(at);
    }

    fn must_stop_engine(&self) -> bool {
        self.step.must_stop_engine()
    }
}

async fn guarded<S: ProbeSampler<Sample = MacSample> + 'static, T>(
    stepper: &Stepper<S>,
    watch: &mut RowWatch,
    work: impl Future<Output = Result<T, End>>,
) -> Result<(T, u64), End> {
    match stepper.step(watch, work).await {
        Stepped::Done(result) => {
            let peak = watch.step.peak().ok_or_else(failed)?.bytes;
            // A response can tighten the ceiling after the last
            // sampler tick, including during the final inventory.
            if peak == 0 || peak.max(watch.high.bytes) > watch.limit() {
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
        (mut oracle, mut spec): (OmlxOracle, RecallSpec),
        stepper: &Stepper<S>,
        cx: &mut MeasureContext<'_>,
        load: &mut RowLoad,
        previous_steps: u32,
        base_context: u64,
    ) -> Result<MeasuredRows, End> {
        let count = self.count;
        let progress = |cx: &mut MeasureContext<'_>, step: u32, detail| {
            cx.recorder.progress(StepProgress {
                step: previous_steps + step,
                steps: previous_steps + steps(self.window),
                detail,
                ..Default::default()
            });
        };
        progress(cx, 1, "Preparing independent Mac row prompts".into());
        // Size all prompts before the first batch so another full request
        // can follow the burst without a token-counting round trip.
        let watch = load.watch.as_mut();
        let budget_bytes = watch.contract.budget_bytes;
        oracle.row_guard = Some(watch.guard.clone());
        watch.next_batch(stepper.sample().await);
        let sampled_pid = watch.initial.engine;
        let alias = quip_models::catalog::catalog_entry(&cx.profile.model)
            .ok_or_else(failed)?
            .mac_profile
            .model_alias;
        let inventory = || async {
            oracle.check_row_model(sampled_pid, alias).await.map_err(|_| {
                End::Failed(
                    "The Mac rows check could not confirm an idle probe process with one matching model. The previous limits stay in place.".into(),
                )
            })
        };
        let ((mut prompts, mixed), _) = guarded(stepper, watch, async {
            inventory().await?;
            let calibration = Calibration::measure(oracle.provider(), &spec)
                .await
                .map_err(|_| failed())?;
            let mut prompts = Vec::new();
            let fixed = usize::from(count + count / 2 + 2);
            let mixed = if self.window > super::AGENT_WINDOW {
                usize::from(count)
            } else {
                0
            };
            for index in 0..fixed + mixed {
                // The first mixed prompt is the only long one in its batch.
                let window = if index > fixed {
                    super::AGENT_WINDOW
                } else {
                    self.window
                };
                spec.seed = spec.seed.wrapping_add(1);
                let markers = Markers::random().map_err(|_| failed())?;
                let prompt = RecallPrompt::build(
                    oracle.provider(),
                    &spec,
                    &calibration,
                    markers,
                    window - VALIDATION_MARGIN_TOKENS,
                )
                .await
                .map_err(|_| failed())?;
                prompts.push((window, prompt));
            }
            let mixed = prompts.split_off(fixed);
            Ok((prompts, mixed))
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
        let (half, half_answers) = batch(
            &oracle,
            half,
            self.window,
            stepper,
            watch,
            cx.recorder.prompt_observer(),
        )
        .await?;
        progress(cx, 3, format!("Checking {count} simultaneous Mac requests"));
        let (full, full_answers) = batch(
            &oracle,
            prompts,
            self.window,
            stepper,
            watch,
            cx.recorder.prompt_observer(),
        )
        .await?;
        progress(
            cx,
            4,
            "Checking a full request immediately after the burst".into(),
        );
        let (after_burst, after_burst_answers) = batch(
            &oracle,
            after_burst,
            self.window,
            stepper,
            watch,
            cx.recorder.prompt_observer(),
        )
        .await?;
        progress(cx, 5, "Checking consecutive full requests".into());
        let (sequential, sequential_answers) = batch(
            &oracle,
            sequential,
            self.window,
            stepper,
            watch,
            cx.recorder.prompt_observer(),
        )
        .await?;
        // Keep the original burst and sequential measurements adjacent.
        // This final batch never raises the staged cap or request count.
        let (mixed, mixed_answers) = if mixed.is_empty() {
            (None, None)
        } else {
            progress(
                cx,
                6,
                "Checking a long Mac request alongside shorter requests".into(),
            );
            let (answers, peak) = collect_batch(
                &oracle,
                mixed,
                stepper,
                watch,
                cx.recorder.prompt_observer(),
            )
            .await?;
            // The single resident launch, like the decision code, uses
            // the measured count rather than the automatic target's count.
            let mut profile = cx.profile.clone();
            profile.instances = 1;
            let batch = Mixed::measure(self, budget_bytes, &profile, base_context, &answers, peak)?;
            (Some(batch), Some(answers))
        };
        // Keep the last inventory read outside all timed batches, under
        // the same deadline and original resource and process checks.
        watch.next_batch(stepper.sample().await);
        guarded(stepper, watch, inventory()).await?;
        let mut check = Check {
            rows: self,
            mixed,
            budget_bytes,
            full,
            half,
            after_burst,
            sequential,
            store_ns_per_token: 0,
        };
        check.store_ns_per_token = check.store_bound();
        Ok(MeasuredRows {
            check,
            half: half_answers,
            full: full_answers,
            after_burst: after_burst_answers,
            sequential: sequential_answers,
            mixed: mixed_answers,
        })
    }
}

async fn batch<S: ProbeSampler<Sample = MacSample> + 'static>(
    oracle: &OmlxOracle,
    prompts: Vec<(u64, RecallPrompt)>,
    window: u64,
    stepper: &Stepper<S>,
    watch: &mut RowWatch,
    observer: Option<PromptObserver>,
) -> Result<(Sample, Vec<Reply>), End> {
    let (answers, peak) = collect_batch(oracle, prompts, stepper, watch, observer).await?;
    Ok((Sample::from_answers(window, &answers, peak)?, answers))
}

async fn collect_batch<S: ProbeSampler<Sample = MacSample> + 'static>(
    oracle: &OmlxOracle,
    mut prompts: Vec<(u64, RecallPrompt)>,
    stepper: &Stepper<S>,
    watch: &mut RowWatch,
    observer: Option<PromptObserver>,
) -> Result<(Vec<Reply>, u64), End> {
    if let Some(report) = observer {
        observe_batch(&mut prompts, report);
    }
    watch.next_batch(stepper.sample().await);
    guarded(stepper, watch, async {
        // Dropping the set cancels every request on a resource abort.
        let mut requests = tokio::task::JoinSet::new();
        let start = Instant::now();
        for (window, prompt) in prompts {
            let oracle = oracle.clone();
            requests.spawn(async move {
                // The collector starts its own clock inside the request.
                // Place each interval on the same batch clock even when
                // tasks start late or finish in a different order.
                let mut timing = None;
                let answer = oracle
                    .ask_row(&prompt, |sent| {
                        let at = sent.elapsed();
                        let (_, _, last) =
                            timing.get_or_insert((sent.duration_since(start), at, at));
                        *last = at;
                    })
                    .await
                    .map_err(|_| failed())?;
                let (sent, first_text, last_text) = timing.ok_or_else(failed)?;
                Ok(Reply {
                    window,
                    sent,
                    first_text,
                    last_text,
                    answer,
                })
            });
        }
        let mut answers = Vec::new();
        while let Some(reply) = requests.join_next().await {
            answers.push(reply.map_err(|_| failed())??);
        }
        Ok(answers)
    })
    .await
}

/// Sum independent counters against one wall clock. Reporting individual
/// rows would jump backwards as the streams interleave.
fn observe_batch(prompts: &mut [(u64, RecallPrompt)], report: PromptObserver) {
    use std::sync::{Arc, Mutex};
    let counts = prompts
        .iter()
        .map(|(_, prompt)| quip_models::PromptProgress {
            total: prompt.counted_tokens(),
            processed: 0,
            cache: 0,
            time_ms: 0,
        })
        .collect::<Vec<_>>();
    let counts = Arc::new(Mutex::new(counts));
    let start = Instant::now();
    for (index, (_, prompt)) in prompts.iter_mut().enumerate() {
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

// Keep each requested window paired with its answer until the whole
// batch passes. A single minimum cannot verify a long row beside short
// ones, even when the engine confirmed every prompt's own count.
#[derive(Clone)]
struct Reply {
    window: u64,
    sent: Duration,
    first_text: Duration,
    last_text: Duration,
    answer: Answer,
}

struct Decode {
    aggregate_milli_tokens_per_second: u64,
    first_token_ms: u64,
}

const MAX_BURST_SPREAD: Duration = Duration::from_secs(2);

/// Live replies and saved mixed observations use the same batch clock.
struct TextOverlap {
    latest_start: Duration,
    earliest_end: Duration,
    latest_end: Duration,
}

impl TextOverlap {
    fn new() -> Self {
        Self {
            latest_start: Duration::ZERO,
            earliest_end: Duration::MAX,
            latest_end: Duration::ZERO,
        }
    }

    fn include(&mut self, first: Duration, last: Duration) {
        self.latest_start = self.latest_start.max(first);
        self.earliest_end = self.earliest_end.min(last);
        self.latest_end = self.latest_end.max(last);
    }

    fn valid(&self) -> bool {
        self.latest_start < self.earliest_end
            && self
                .latest_end
                .checked_sub(self.earliest_end)
                .is_some_and(|spread| spread <= MAX_BURST_SPREAD)
    }
}

impl Decode {
    fn measure(answers: &[Reply]) -> Result<Self, End> {
        if !(1..=16).contains(&answers.len()) {
            return Err(failed());
        }
        let mut earliest_first_token = Duration::MAX;
        let mut latest_first_token = Duration::ZERO;
        let mut text = TextOverlap::new();
        let mut earliest_finish = Duration::MAX;
        let mut latest_finish = Duration::ZERO;
        let mut decoded = 0u64;
        for row in answers {
            let answer = &row.answer;
            let first_token = answer.first_token.ok_or_else(failed)?;
            if !answer.passed()
                || !sized_for(row.window, answer.counted_tokens)
                || row.first_text < first_token
                || row.last_text > answer.elapsed
            {
                return Err(failed());
            }
            let at = |elapsed| row.sent.checked_add(elapsed).ok_or_else(failed);
            let first = at(first_token)?;
            let end = at(answer.elapsed)?;
            earliest_first_token = earliest_first_token.min(first);
            latest_first_token = latest_first_token.max(first);
            text.include(at(row.first_text)?, at(row.last_text)?);
            earliest_finish = earliest_finish.min(end);
            latest_finish = latest_finish.max(end);
            let output = answer
                .output_tokens
                .filter(|n| (2..=u64::from(RECALL_OUTPUT_TOKENS)).contains(n))
                .ok_or_else(failed)?;
            decoded += output - 1;
        }
        // One text delta starts and ends at the same instant, so it
        // cannot prove overlap. Count the full response for throughput.
        if !text.valid() || latest_finish - earliest_finish > MAX_BURST_SPREAD {
            return Err(failed());
        }
        let aggregate_milli_tokens_per_second =
            (decoded as f64 * 1000.0 / (latest_finish - earliest_first_token).as_secs_f64()) as u64;
        let first_token_ms = latest_first_token
            .as_millis()
            .try_into()
            .map_err(|_| failed())?;
        if aggregate_milli_tokens_per_second == 0 || first_token_ms == 0 {
            return Err(failed());
        }
        Ok(Self {
            aggregate_milli_tokens_per_second,
            first_token_ms,
        })
    }
}

impl Mixed {
    fn allocation(
        rows: Rows,
        budget: u64,
        profile: &crate::capacity::CapacityProfile,
        context: u64,
    ) -> String {
        crate::capacity::digest(&[
            "mac-fixed-mixed-v1",
            &profile.digest(),
            &context.to_string(),
            &budget.to_string(),
            &rows.window.to_string(),
            &rows.count.to_string(),
            &super::AGENT_WINDOW.to_string(),
        ])
    }

    fn measure(
        rows: Rows,
        budget: u64,
        profile: &crate::capacity::CapacityProfile,
        context: u64,
        answers: &[Reply],
        peak_bytes: u64,
    ) -> Result<Self, End> {
        Decode::measure(answers)?;
        let mut prompts = Vec::with_capacity(answers.len());
        for row in answers {
            let at = |t| row.sent.checked_add(t).ok_or_else(failed);
            prompts.push(MixedPrompt {
                window: row.window,
                tokens: row.answer.counted_tokens,
                first_text: at(row.first_text)?,
                last_text: at(row.last_text)?,
            });
        }
        let batch = Self {
            allocation: Self::allocation(rows, budget, profile, context),
            peak_bytes,
            prompts,
        };
        batch
            .validate(rows, budget, profile, context)
            .map_err(|_| failed())?;
        Ok(batch)
    }

    fn validate(
        &self,
        rows: Rows,
        budget: u64,
        profile: &crate::capacity::CapacityProfile,
        context: u64,
    ) -> Result<(), &'static str> {
        if rows.window <= super::AGENT_WINDOW
            || self.prompts.len() != usize::from(rows.count)
            || !(1..=budget).contains(&self.peak_bytes)
            || self.allocation != Self::allocation(rows, budget, profile, context)
        {
            return Err(INVALID);
        }
        // Replies arrive in completion order. Only one must have the
        // long window, and all must overlap before any one finishes.
        let mut long = 0;
        let mut text = TextOverlap::new();
        for prompt in &self.prompts {
            if prompt.window == rows.window {
                long += 1;
            } else if prompt.window != super::AGENT_WINDOW {
                return Err(INVALID);
            }
            if !sized_for(prompt.window, prompt.tokens) {
                return Err(INVALID);
            }
            text.include(prompt.first_text, prompt.last_text);
        }
        if long != 1 || !text.valid() {
            return Err(INVALID);
        }
        Ok(())
    }
}

impl Sample {
    fn from_answers(window: u64, answers: &[Reply], peak_bytes: u64) -> Result<Self, End> {
        // The fixed-row record can only describe a uniform batch.
        if answers.iter().any(|row| row.window != window) {
            return Err(failed());
        }
        let decode = Decode::measure(answers)?;
        Ok(Self {
            count: answers.len() as u8,
            peak_bytes,
            shortest_prompt: answers
                .iter()
                .map(|row| row.answer.counted_tokens)
                .min()
                .ok_or_else(failed)?,
            aggregate_milli_tokens_per_second: decode.aggregate_milli_tokens_per_second,
            first_token_ms: decode.first_token_ms,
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

    const WINDOW: u64 = 131_072;

    fn reply(sent: u64, first: u64) -> Reply {
        Reply {
            window: WINDOW,
            sent: Duration::from_millis(sent),
            first_text: Duration::from_millis(first),
            last_text: Duration::from_millis(first + 2000),
            answer: Answer {
                recalled: true,
                complete: true,
                prompt_tokens: Some(130_048),
                counted_tokens: 130_048,
                output_tokens: Some(251),
                first_token: Some(Duration::from_millis(first)),
                elapsed: Duration::from_millis(first + 2000),
            },
        }
    }

    pub(super) fn check() -> Check {
        let run =
            |n, first| Sample::from_answers(WINDOW, &vec![reply(0, first); n], 64000).unwrap();
        let mut check = Check {
            rows: Rows::new(4, 131_072).unwrap(),
            mixed: None,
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

    fn observed_run() -> (
        crate::capacity::CapacityProbeReport,
        CapacityReceipt,
        MeasuredRows,
    ) {
        use crate::capacity::records::tests::report;
        let mut report = report();
        let mut base = base();
        report
            .profile
            .backend_revision
            .clone_from(&base.profile.backend_revision);
        report.decision.context_tokens = base.context_tokens;
        let step = report.steps.last_mut().unwrap();
        step.context_tokens = Some(base.context_tokens);
        step.prompt_tokens = Some(base.context_tokens - VALIDATION_MARGIN_TOKENS);
        let mut failed = step.clone();
        failed.context_tokens = Some(base.context_tokens + 4096);
        failed.prompt_tokens = Some(base.context_tokens + 4096 - VALIDATION_MARGIN_TOKENS);
        failed.outcome = crate::capacity::ProbeStepOutcome::DecodeSlow;
        report.steps.push(failed);
        base.profile = report.profile.clone();
        base.measured_at_ms = report.measured_at_ms;
        report.conditions.os_reserve_percent = Some(25);
        let others = 20 << 30;
        report.conditions.others_bytes = Some(others);
        let budget = crate::capacity::probe::contract::budget_from_others(128 << 30, others, 25);
        let mut check = check();
        check.budget_bytes = budget;
        let mut short = reply(20, 30);
        short.window = super::super::AGENT_WINDOW;
        short.answer.counted_tokens = short.window - VALIDATION_MARGIN_TOKENS;
        short.answer.prompt_tokens = Some(short.answer.counted_tokens);
        let mixed = vec![short.clone(), reply(0, 60), short.clone(), short];
        check.mixed = Some(
            Mixed::measure(
                check.rows,
                budget,
                &base.profile,
                base.context_tokens,
                &mixed,
                64000,
            )
            .unwrap(),
        );
        let run = MeasuredRows {
            check,
            half: vec![reply(0, 1000); 2],
            full: vec![reply(0, 1000); 4],
            after_burst: vec![reply(0, 6100)],
            sequential: vec![reply(0, 1000)],
            mixed: Some(mixed),
        };
        (report, base, run)
    }

    #[test]
    fn row_observations_require_the_largest_successful_ordinary_validation() {
        let (mut report, base, run) = observed_run();
        let rows = run
            .observations(&report, &base, 60000, 86 << 30, 96 << 30)
            .unwrap();
        assert!(rows.validate(&report).is_ok());
        report.steps.last_mut().unwrap().outcome = crate::capacity::ProbeStepOutcome::Passed;
        assert!(rows.validate(&report).is_err());
    }

    #[test]
    fn consecutive_row_batches_must_fit_the_reported_probe_duration() {
        let (mut report, base, mut run) = observed_run();
        // One half-batch request starts 1.5 ms after the other.
        run.half[0].sent = Duration::from_micros(1_500);
        let peak = run.check.half.peak_bytes;
        run.check.half = Sample::from_answers(WINDOW, &run.half, peak).unwrap();
        let rows = run
            .observations(&report, &base, 60000, 86 << 30, 96 << 30)
            .unwrap();
        report.duration_ms = 3_001 + 3_000 + 8_100 + 3_000 + 2_060;
        assert!(rows.validate(&report).is_ok());
        report.duration_ms -= 1;
        assert!(rows.validate(&report).is_err());
    }

    #[test]
    fn a_newer_report_cannot_activate_cancelled_or_rolled_back_rows() {
        let (mut report, base, run) = observed_run();
        let mut previous = base.clone();
        previous.measured_at_ms -= 1;
        let (_root, state) = crate::capacity::tests::state();
        run.check.save(&state, &previous).unwrap();
        write_receipt(&state, &previous).unwrap();
        let resolve = || {
            run.check
                .rows
                .resolve(&state, &read_receipt(&state, &base.profile), false)
                .unwrap()
                .receipt
        };
        let original = resolve();
        let rows = run
            .observations(&report, &base, 60000, 86 << 30, 96 << 30)
            .unwrap();
        report.attach_rows(rows);
        assert!(report.rows.is_some());
        crate::capacity::write_report(&state, &report).unwrap();
        // A cancellation just after deciding leaves this diagnostic only.
        assert_eq!(resolve(), original);
        // A failed launch can restore the earlier slot even when the
        // attempted receipt, row checks and observations were all saved.
        run.check.save(&state, &base).unwrap();
        write_receipt(&state, &base).unwrap();
        assert_ne!(resolve(), original);
        write_receipt(&state, &previous).unwrap();
        assert_eq!(resolve(), original);
        assert_eq!(
            crate::capacity::read_report(&state, "omlx", &base.profile.model).unwrap(),
            Some(report)
        );
    }

    #[test]
    fn optional_row_observations_fit_together_or_preserve_the_original_report() {
        use crate::capacity::{MAX_CAPACITY_REPORT_BYTES, read_report, write_report};
        let (mut report, base, run) = observed_run();
        let rows = run
            .observations(&report, &base, 60000, 86 << 30, 96 << 30)
            .unwrap();
        let mut valid = report.clone();
        valid.attach_rows(rows.clone());
        assert_eq!(valid.schema_version, 2);
        assert_eq!(valid.rows.as_deref(), Some(&rows));
        let (_root, state) = crate::capacity::tests::state();
        write_report(&state, &valid).unwrap();
        let mut stale = valid.clone();
        stale.conditions.others_bytes = report.conditions.others_bytes.map(|n| n + 1);
        assert!(write_report(&state, &stale).is_err());
        let mut changed = valid.clone();
        changed.measured_at_ms += 1;
        assert!(write_report(&state, &changed).is_err());
        assert_eq!(
            read_report(&state, "omlx", &report.profile.model).unwrap(),
            Some(valid)
        );

        while serde_json::to_vec_pretty(&report).unwrap().len() < MAX_CAPACITY_REPORT_BYTES - 2000 {
            report.decision.reasons.push("x".repeat(1500));
        }
        let original = report.clone();
        report.attach_rows(rows);
        assert_eq!(report, original);
        write_report(&state, &report).unwrap();
        assert!(
            !serde_json::to_value(&report)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("rows")
        );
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
                .contains("preset:d725988f plan:")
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
    fn a_row_writer_never_guesses_the_active_slot_after_a_read_error() {
        let (_root, state) = crate::capacity::tests::state();
        let base = base();
        let mut next = base.clone();
        next.measured_at_ms += 1;
        let check = check();
        check.save(&state, &base).unwrap();
        write_receipt(&state, &base).unwrap();
        let dir = state.join("capacity");
        let [active, inactive] = names(&base.profile.model).map(|name| dir.join(name));
        let before = fs::read(&active).unwrap();
        for file in [
            &active,
            &dir.join(crate::capacity::receipt_name(&base.profile)),
        ] {
            // The private reader must refuse even when run as the file owner.
            fs::set_permissions(file, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(check.save(&state, &next).is_err());
            fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(fs::read(&active).unwrap(), before);
            assert!(!inactive.try_exists().unwrap());
        }
        check.save(&state, &next).unwrap();
        assert_eq!(verified_rows(&state, &base), Some(check.rows));
        assert_eq!(verified_rows(&state, &next), Some(check.rows));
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
    fn resident_row_estimates_follow_the_same_cache_cost_as_the_single_request() {
        use quip_models::catalog::{MODEL_CATALOG, MUSE_FAMILY, NANO_FAMILY};
        for entry in MODEL_CATALOG {
            if !matches!(entry.family, MUSE_FAMILY | NANO_FAMILY) {
                continue;
            }
            let rows = Rows::new(4, 131_072).unwrap();
            let copy = rows.copy(entry.id);
            let cost = crate::capacity::plan::InstanceCost::mac_estimate(entry.id);
            assert_eq!(copy.bytes_per_token, cost.bytes_per_token);
            assert!(rows.fits(entry.id, 729_088));
            assert!(!rows.fits(entry.id, 524_288));
            let Plan::Mac { bytes, .. } = rows.pool(entry.id) else {
                unreachable!()
            };
            assert_eq!(u128::from(bytes), copy.charge(4, rows.window, true));
        }
    }

    #[test]
    fn every_row_must_fit_and_all_checks_must_pass() {
        let model = quip_models::catalog::DEFAULT_MODEL_ID;
        for (n, w) in [(8, 65_536), (4, 131_072), (2, 262_144)] {
            let rows = Rows::new(n, w).unwrap();
            assert!(rows.fits(model, 729_088));
            assert!(!rows.fits(model, u64::from(n) * w));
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
        assert!(Sample::from_answers(WINDOW, &[reply(0, 10), reply(3000, 10)], 32).is_err());
        let mut missed = reply(0, 20);
        missed.answer.recalled = false;
        assert!(Sample::from_answers(WINDOW, &[reply(0, 10), missed], 32).is_err());
        let sample = Sample::from_answers(WINDOW, &[reply(0, 10), reply(0, 10)], 32).unwrap();
        assert_eq!(sample.aggregate_milli_tokens_per_second, 250_000);
    }

    #[test]
    fn each_prompt_must_match_its_own_window_before_summarizing_a_batch() {
        let long = reply(0, 60);
        let mut short = reply(20, 30);
        short.window = WINDOW / 2;
        short.answer.counted_tokens =
            short.window - VALIDATION_MARGIN_TOKENS - SIZING_WINDOW_TOKENS;
        short.answer.prompt_tokens = Some(short.answer.counted_tokens);
        // Completion order need not be dispatch order. Exercise both
        // edges of the allowed sizing range in the same batch.
        let mut replies = [short.clone(), long, short.clone()];
        let timing = Decode::measure(&replies).unwrap();
        assert_eq!(timing.first_token_ms, 60);
        assert!(Sample::from_answers(WINDOW, &replies, 32).is_err());
        assert!(Sample::from_answers(WINDOW / 2, &replies, 32).is_err());

        // A minimum alone would still report the same valid short count.
        for counted in [
            short.answer.counted_tokens,
            WINDOW - VALIDATION_MARGIN_TOKENS - SIZING_WINDOW_TOKENS - 1,
            WINDOW - VALIDATION_MARGIN_TOKENS + 1,
        ] {
            replies[1].answer.counted_tokens = counted;
            replies[1].answer.prompt_tokens = Some(counted);
            assert!(replies[1].answer.passed());
            assert!(Decode::measure(&replies).is_err());
        }
        let mut over = reply(0, 10);
        over.answer.counted_tokens += 1;
        over.answer.prompt_tokens = Some(over.answer.counted_tokens);
        assert!(Sample::from_answers(WINDOW, &[reply(0, 10), over], 32).is_err());
    }

    #[test]
    fn a_mixed_batch_belongs_to_one_launch_and_keeps_the_fixed_window() {
        assert_eq!(steps(65_536), 5);
        assert_eq!(steps(131_072), 6);
        assert_eq!(steps(262_144), 6);
        let mut check = check();
        let rows = check.rows;
        let base = base();
        let long = reply(0, 60);
        let mut short = reply(20, 30);
        short.window = super::super::AGENT_WINDOW;
        short.answer.counted_tokens = short.window - VALIDATION_MARGIN_TOKENS;
        short.answer.prompt_tokens = Some(short.answer.counted_tokens);
        let replies = [short.clone(), long.clone(), short.clone(), short.clone()];
        let measure = |answers: &[Reply]| {
            Mixed::measure(
                rows,
                check.budget_bytes,
                &base.profile,
                base.context_tokens,
                answers,
                64000,
            )
        };
        for invalid in [
            vec![long.clone(); 4],
            vec![short.clone(); 4],
            vec![long.clone(), short.clone(), short.clone()],
            vec![long.clone(), long.clone(), short.clone(), short.clone()],
        ] {
            assert!(measure(&invalid).is_err());
        }
        let mut missed = replies.clone();
        missed[1].answer.recalled = false;
        assert!(measure(&missed).is_err());
        check.mixed = Some(measure(&replies).unwrap());

        let root = tempfile::tempdir().unwrap();
        let state = root.path();
        check.save(state, &base).unwrap();
        let lookup = ReceiptLookup::Matched(base.clone());
        let checked = rows.resolve(state, &lookup, false).unwrap();
        assert_eq!(checked.receipt, rows.receipt(&base).unwrap());
        assert_eq!(checked.hold, check.hold());
        assert!(rows.resolve(state, &lookup, true).is_err());
        let (slot, record) = saved(state, &base).unwrap();
        assert_eq!(record.schema_version, 2);
        assert_eq!(record.check, check);
        let directory = crate::settings::filesystem::Directory::open(&state.join("capacity"))
            .unwrap()
            .unwrap();
        assert_eq!(
            removal_files(&directory, &base.profile.model),
            [names(&base.profile.model)[slot].clone()]
        );

        // A live observation cannot be saved under a different base,
        // even if a derived fixed receipt could be built from it.
        for fault in 0..5 {
            let mut other = base.clone();
            match fault {
                0 => other.profile.host.push('2'),
                1 => other.profile.weights.push('2'),
                2 => other.profile.backend_revision.insert(0, '2'),
                3 => other.profile.model = "qwen4-standard".into(),
                _ => other.context_tokens -= 4096,
            }
            let destination = tempfile::tempdir().unwrap();
            assert!(
                check.save(destination.path(), &other).is_err(),
                "fault {fault}"
            );
        }

        let path = state
            .join("capacity")
            .join(&names(&base.profile.model)[slot]);
        // All rows still overlap. The last text from the long row must
        // also fall within the same two-second burst as the short rows.
        for (spread, accepted) in [(2000, true), (2001, false)] {
            let mut altered = record.clone();
            let prompts = &mut altered.check.mixed.as_mut().unwrap().prompts;
            prompts[1].last_text = prompts[0].last_text + Duration::from_millis(spread);
            fs::write(&path, serde_json::to_vec(&altered).unwrap()).unwrap();
            assert_eq!(
                rows.resolve(state, &lookup, false).is_ok(),
                accepted,
                "last text spread {spread} ms"
            );
        }
        for fault in 0..11 {
            let mut altered = record.clone();
            let mixed = altered.check.mixed.as_mut().unwrap();
            match fault {
                0 => mixed.prompts[1].tokens = short.answer.counted_tokens,
                1 => mixed.prompts[1].window = short.window,
                2 => mixed.prompts[0].last_text = mixed.prompts[1].first_text,
                3 => mixed.prompts.clear(),
                4 => mixed.peak_bytes = check.budget_bytes + 1,
                5 => altered.check.budget_bytes += 1,
                6 => mixed.allocation.clear(),
                7 => altered.schema_version = 1,
                8 => mixed.prompts[1] = mixed.prompts[0].clone(),
                9 => mixed.prompts[0] = mixed.prompts[1].clone(),
                _ => altered.check.mixed = None,
            }
            fs::write(&path, serde_json::to_vec(&altered).unwrap()).unwrap();
            assert!(
                rows.resolve(state, &lookup, false).is_err(),
                "fault {fault}"
            );
        }
    }

    #[test]
    fn delayed_finish_events_cannot_turn_serial_output_into_overlap() {
        let mut early = reply(0, 10);
        let late = reply(100, 10);
        early.last_text = Duration::from_millis(110);
        // The last text of one reply and the first of the next touch.
        // Both streams stay open for nearly two more seconds.
        assert!(Decode::measure(&[early.clone(), late.clone()]).is_err());
        early.last_text += Duration::from_millis(1);
        assert!(Decode::measure(&[early.clone(), late.clone()]).is_ok());
        // A chain of overlapping pairs can still lack a common interval.
        let middle = reply(50, 10);
        assert!(Decode::measure(&[early, middle, reply(150, 10)]).is_err());
        // Late metadata can also mask a burst that finished too far apart.
        let mut early = reply(0, 10);
        early.last_text = Duration::from_millis(100);
        let mut late_text = reply(0, 20);
        late_text.answer.elapsed = Duration::from_millis(2200);
        late_text.last_text = Duration::from_millis(2101);
        assert!(Decode::measure(&[early, late_text]).is_err());
        let mut single = reply(0, 10);
        single.last_text = single.answer.first_token.unwrap();
        assert!(Decode::measure(&[single, late]).is_err());
    }

    #[test]
    fn thinking_does_not_extend_the_interval_of_visible_text() {
        let mut early = reply(0, 10);
        early.last_text = Duration::from_millis(200);
        let mut late = reply(0, 10);
        late.first_text = early.last_text;
        assert!(Decode::measure(&[early.clone(), late.clone()]).is_err());
        late.first_text -= Duration::from_millis(1);
        let timing = Decode::measure(&[early, late]).unwrap();
        assert_eq!(timing.first_token_ms, 10);
        assert_eq!(timing.aggregate_milli_tokens_per_second, 250_000);

        let mut combined = reply(0, 10);
        combined.first_text = Duration::from_millis(50);
        combined.last_text = combined.first_text;
        assert!(Decode::measure(&[combined]).is_err());
    }

    #[test]
    fn only_consistent_timings_counts_and_confirmed_prompts_can_pass() {
        assert!(Decode::measure(&[]).is_err());
        let too_many = vec![reply(0, 10); 17];
        assert!(Decode::measure(&too_many).is_err());
        assert!(Decode::measure(&[reply(0, 0)]).is_err());
        for fault in 0..10 {
            let mut row = reply(0, 10);
            match fault {
                0 => row.answer.complete = false,
                1 => row.answer.prompt_tokens = None,
                2 => row.answer.first_token = None,
                3 => row.answer.output_tokens = Some(1),
                4 => row.answer.output_tokens = Some(u64::from(RECALL_OUTPUT_TOKENS) + 1),
                5 => row.sent = Duration::MAX,
                6 => row.last_text += Duration::from_nanos(1),
                7 => row.answer.elapsed += Duration::from_millis(2001),
                8 => row.first_text -= Duration::from_millis(1),
                _ => row.answer.prompt_tokens = Some(row.answer.counted_tokens + 1),
            }
            assert!(
                Decode::measure(&[reply(0, 10), row]).is_err(),
                "fault {fault}"
            );
        }
    }

    fn test_watch(initial: MacSample) -> RowWatch {
        let watch = RowWatch::new(initial, 800, 900);
        watch.guard.observe(Some(850)).unwrap();
        watch
    }

    fn reading() -> MacSample {
        use crate::capacity::host::mac::ProcessFootprint;
        MacSample {
            at: Duration::ZERO,
            free_percent: Some(60),
            swap_used_bytes: Some(0),
            engine: Some(42),
            footprint: Some(ProcessFootprint::from_counters(600, 700)),
            neighbor: Neighbor::Absent,
        }
    }

    #[test]
    fn one_unreadable_sample_blocks_rows_even_at_a_batch_boundary() {
        // An unreadable baseline must not qualify for a pressure retry.
        let mut initial = reading();
        initial.free_percent = Some(11);
        initial.footprint = None;
        assert_eq!(
            test_watch(initial).current_abort(),
            Some(Abort::Unreadable(Reading::Footprint))
        );
        for fault in 0..8 {
            let mut bad = reading();
            match fault {
                0 => bad.free_percent = None,
                1 => bad.swap_used_bytes = None,
                2 => bad.engine = None,
                3 => bad.engine = Some(43),
                4 => bad.footprint = None,
                5 => bad.neighbor = Neighbor::Unreadable,
                6 => bad.footprint.as_mut().unwrap().current_bytes = 0,
                _ => bad.free_percent = Some(101),
            }
            let mut ordinary = MacWatch::new(MacContract { budget_bytes: 800 }, reading());
            assert_eq!(ordinary.observe(bad.clone()), None);
            // The initial sample establishes the process identity. A
            // different process can only be detected on a later read.
            assert_eq!(
                test_watch(bad.clone()).current_abort().is_none(),
                fault == 3
            );
            let mut rows = test_watch(reading());
            assert!(rows.observe(bad.clone()).is_some(), "fault {fault}");
            rows.next_batch(bad);
            assert!(rows.current_abort().is_some(), "fault {fault}");
        }
    }

    #[test]
    fn rows_keep_the_load_peak_when_the_warmup_guard_arrives_late() {
        let load = || {
            let mut watch = RowWatch::new(reading(), 800, 900);
            assert_eq!(watch.current_abort(), None);
            let mut spike = reading();
            spike.footprint.as_mut().unwrap().lifetime_max_bytes = None;
            spike.footprint.as_mut().unwrap().current_bytes = 750;
            assert_eq!(watch.observe(spike), None);
            assert_eq!(watch.observe(reading()), None);
            watch
        };
        assert!(load().loaded(Some(749)).is_err());
        let mut loaded = load().loaded(Some(750)).unwrap();
        assert_eq!(loaded.resident_bytes, 600);
        loaded.watch.next_batch(reading());
        assert_eq!(loaded.watch.current_abort(), None);
        loaded.guard().observe(Some(740)).unwrap();
        assert!(matches!(
            loaded.watch.observe(reading()),
            Some(Abort::Footprint { bytes: 750, .. })
        ));
    }

    #[test]
    fn a_lower_guard_must_cover_prior_samples_without_a_lifetime_counter() {
        let mut sample = reading();
        sample.footprint.as_mut().unwrap().lifetime_max_bytes = None;
        let mut rows = test_watch(sample.clone());
        let mut spike = sample.clone();
        spike.footprint.as_mut().unwrap().current_bytes = 750;
        assert_eq!(rows.observe(spike), None);
        rows.next_batch(sample.clone());
        assert_eq!(rows.step.peak().unwrap().bytes, 600);
        rows.guard.observe(Some(750)).unwrap();
        assert_eq!(rows.observe(sample.clone()), None);
        rows.guard.observe(Some(749)).unwrap();
        assert!(matches!(
            rows.observe(sample),
            Some(Abort::Footprint {
                bytes: 750,
                budget_bytes: 749,
                source: PeakSource::Sampled,
            })
        ));
    }

    #[test]
    fn batches_keep_their_own_peak_and_the_initial_swap_limit() {
        use crate::capacity::probe::contract::MAC_SWAP_GROWTH_BYTES;
        let mut rows = test_watch(reading());
        assert_eq!(rows.current_abort(), None);
        let mut next = reading();
        next.swap_used_bytes = Some(MAC_SWAP_GROWTH_BYTES);
        next.footprint.as_mut().unwrap().current_bytes = 750;
        rows.next_batch(next.clone());
        assert_eq!(rows.current_abort(), None);
        assert_eq!(rows.step.peak().unwrap().bytes, 750);
        next.swap_used_bytes = Some(MAC_SWAP_GROWTH_BYTES + 1);
        assert!(matches!(rows.observe(next), Some(Abort::SwapGrowth { .. })));
        let mut spike = reading();
        spike.footprint.as_mut().unwrap().lifetime_max_bytes = Some(801);
        rows.next_batch(spike);
        assert!(matches!(
            rows.current_abort(),
            Some(Abort::Footprint { .. })
        ));
        rows.next_batch(reading());
        let mut low = reading();
        low.free_percent = Some(11);
        assert!(matches!(rows.observe(low), Some(Abort::FreeMemory { .. })));
    }

    #[tokio::test]
    async fn the_row_guard_checks_before_dispatch_and_on_the_last_sample() {
        use crate::capacity::probe::{
            ManualClock, ProbeCancel, TimeBudget,
            sample::tests::{MacFrame, mac_sampler},
        };
        use std::sync::{Arc, Mutex};

        let clock = Arc::new(ManualClock::default());
        let (sampler, mac) = mac_sampler(&clock, MacFrame::new(60, 0).with_footprint(600, 700));
        let stepper = Stepper::new(
            Arc::new(Mutex::new(sampler)),
            ProbeCancel::new(),
            TimeBudget::mac(clock),
        );
        let mut rows = test_watch(stepper.sample().await);
        assert_eq!(
            guarded(&stepper, &mut rows, async { Ok(()) }).await,
            Ok(((), 600))
        );
        rows.next_batch(stepper.sample().await);
        let result = guarded(&stepper, &mut rows, async {
            mac.0.change(|frame| frame.swap = None);
            Ok(())
        })
        .await;
        assert_eq!(result, Err(failed()));
        rows.next_batch(stepper.sample().await);
        assert_eq!(
            guarded::<_, ()>(&stepper, &mut rows, async {
                panic!("an unsafe row request started")
            })
            .await,
            Err(failed())
        );
    }
}
