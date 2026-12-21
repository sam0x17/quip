//! Explicit Linux plans share the history budget with ordinary GPU receipts.
//! A profile alone cannot authorize an explicit plan's allocation.

use super::*;
use crate::capacity::{
    digest,
    elastic::{
        self, CapacityPlan, CopySpec, KvCache, Layout, Measurements, Memory, MemoryBudget, Role,
    },
    plan::{LinuxLayout, MIB},
    probe::overlap::{Evidence, Proof},
    read_applied, read_receipt,
    records::{check_run_id, valid_receipt_digest},
};
use crate::engine::pool;

/// Samples from the same completed probe, in worker and then CUDA order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanSample {
    pub run_id: String,
    pub concurrency_validated: u32,
    pub free_after_mix_mib: Vec<u64>,
    pub peak_bytes: Vec<u64>,
}

/// A checked allocation. Its receipt describes the first copy only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanMeasurement {
    pub measurement: Validation,
    pub plan_digest: String,
    pub allocation_digest: String,
    pub pools: Vec<u64>,
    pub sample: PlanSample,
    pub primary_digest: String,
    rates: Rates,
    overlap: Option<Evidence>,
    evidence_digest: String,
}

/// Exact decimal round trips keep the validation checksum independent of
/// the JSON reader's floating-point rounding mode. Decode starts at one
/// stream and includes every occupancy in order.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rates {
    window: u64,
    baseline_window: u64,
    baseline_decode: String,
    prefill: String,
    decode: Vec<String>,
}

impl Rates {
    fn measured(data: &Measurements, slots: u32) -> Option<Self> {
        if !(1..=16).contains(&slots) || !data.complete_gpu_sample(slots) {
            return None;
        }
        let mut decode = vec![data.single_decode.to_string()];
        decode.extend((2..=slots as u8).map(|n| data.aggregate[&n].to_string()));
        Some(Self {
            window: data.validated_window,
            baseline_window: data.baseline_window,
            baseline_decode: data.baseline_decode.to_string(),
            prefill: data.prefill.to_string(),
            decode,
        })
    }

    fn valid(&self, slots: u32) -> bool {
        self.window > 0
            && self.window <= quip_types::FULL_CONTEXT_TOKENS
            && self.baseline_window > 0
            && self.decode.len() == slots as usize
            && self
                .decode
                .iter()
                .chain([&self.baseline_decode, &self.prefill])
                .all(|raw| {
                    raw.len() <= 340
                        && raw.parse::<f64>().is_ok_and(|rate| {
                            rate.is_finite() && rate > 0. && rate.to_string() == *raw
                        })
                })
    }
}

// Keep the original entry shape for ordinary receipts, including those
// imported from schema 1. Neither variant accepts fields from the other.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Entry {
    Profile(Box<Validation>),
    Plan(Box<PlanMeasurement>),
}

impl From<Validation> for Entry {
    fn from(value: Validation) -> Self {
        Self::Profile(Box::new(value))
    }
}

impl Entry {
    pub(super) fn ordinary(self) -> Option<Validation> {
        match self {
            Self::Profile(value) => Some(*value),
            Self::Plan(_) => None,
        }
    }

    pub(super) fn measurement(&self) -> &Validation {
        match self {
            Self::Profile(value) => value,
            Self::Plan(value) => &value.measurement,
        }
    }

    pub(super) fn key(&self) -> (&str, Option<(&str, &str)>) {
        let plan = match self {
            Self::Profile(_) => None,
            // The allocation includes the exact plan and pool size.
            // Different worker presets can still share that allocation.
            Self::Plan(value) => Some((
                value.allocation_digest.as_str(),
                value.primary_digest.as_str(),
            )),
        };
        (&self.measurement().profile_digest, plan)
    }

    pub(super) fn validate(&self) -> Result<(), &'static str> {
        self.measurement().validate()?;
        if let Self::Plan(entry) = self {
            let base = &entry.measurement;
            let sample = &entry.sample;
            let cards = base.used_gpus.len().max(1);
            check_run_id(&sample.run_id)?;
            if base.profile.backend != "llama.cpp"
                || base.profile.ple_ssd_offload
                || base.method.rsplit_once("; run ").map(|(_, run)| run)
                    != Some(sample.run_id.as_str())
                || !valid_receipt_digest(Some(&entry.plan_digest))
                || !valid_receipt_digest(Some(&entry.allocation_digest))
                || !valid_receipt_digest(Some(&entry.primary_digest))
                || base.profile.instances != 1
                || entry.pools.len() != 1
                || entry.pools.contains(&0)
                || !(1..=16).contains(&sample.concurrency_validated)
                || !entry.rates.valid(sample.concurrency_validated)
                || !match (&entry.overlap, sample.concurrency_validated) {
                    (None, 1) => true,
                    (Some(proof), n) => proof.valid(n as u8, base.context_tokens),
                    _ => false,
                }
                || sample.free_after_mix_mib.len() != cards
                || sample.peak_bytes.len() != cards
                || sample.peak_bytes.contains(&0)
                || entry.evidence_digest != entry.checksum()
            {
                return Err("capacity plan validation is malformed");
            }
        }
        Ok(())
    }
}

fn pools(evaluation: &elastic::Evaluation) -> Option<Vec<u64>> {
    evaluation
        .domains()
        .map(|domain| match domain {
            pool::Plan::Llama { devices, .. } => devices.iter().copied().min(),
            pool::Plan::Mac { .. } => None,
        })
        .collect()
}

impl PlanMeasurement {
    pub fn aggregate_decode(&self, streams: u8) -> Option<f64> {
        self.rates
            .decode
            .get(usize::from(streams.checked_sub(1)?))?
            .parse()
            .ok()
    }

    fn checksum(&self) -> String {
        let details =
            serde_json::to_string(&(&self.pools, &self.sample, &self.rates, &self.overlap))
                .expect("probe samples serialize");
        digest(&[
            "linux-plan-measurement-v2",
            &self.measurement.receipt_digest,
            &self.plan_digest,
            &self.allocation_digest,
            &self.primary_digest,
            &details,
        ])
    }

    fn matches(&self, plan: &CapacityPlan, memory: &MemoryBudget) -> bool {
        let base = &self.measurement;
        let Ok(evaluation) = elastic::evaluate(plan, memory) else {
            return false;
        };
        let Some(pools) = pools(&evaluation) else {
            return false;
        };
        let primary = &plan.copies[0];
        let context = match primary.layout {
            Layout::Fixed => pools[0] / u64::from(primary.sequences),
            Layout::Shared => pools[0],
        };
        let slots: u32 = plan
            .copies
            .iter()
            .map(|copy| u32::from(copy.sequences))
            .sum();
        let mut free = self.sample.free_after_mix_mib.iter();
        self.plan_digest == plan.digest(&base.profile)
            && self.allocation_digest == plan.validation_digest(&base.profile, memory)
            && self.rates.window == evaluation.largest_routable
            && self
                .overlap
                .as_ref()
                .is_none_or(|proof| proof.matches(primary, context))
            && self.pools == pools
            && base.context_tokens == context
            && self.sample.concurrency_validated == slots
            && evaluation
                .domains()
                .zip(&plan.copies)
                .all(|(domain, copy)| {
                    let pool::Plan::Llama { devices, .. } = domain else {
                        return false;
                    };
                    let Ok(layout) = LinuxLayout::new(copy.sequences, copy.layout, copy.kv_cache)
                    else {
                        return false;
                    };
                    let reserve = layout.reserve().div_ceil(MIB);
                    devices
                        .iter()
                        .all(|_| free.next().is_some_and(|mib| *mib >= reserve))
                })
            && free.next().is_none()
    }
}

/// The worker, GPU inventory and per-device costs used together by a
/// probe. The memory readings are taken before applying Quip's limits.
pub struct PlanProbe<'a> {
    pub target: &'a CapacityTarget,
    /// Full production preset, including context, output and CUDA order.
    pub primary_digest: &'a str,
    pub plan: &'a CapacityPlan,
    pub memory: &'a MemoryBudget,
}

impl PlanProbe<'_> {
    // A managed preset describes one worker, including a layer split.
    // Independent workers need their own ordered preset identities.
    fn checked_memory(&self, sample: &PlanSample) -> Option<MemoryBudget> {
        let [copy] = self.plan.copies.as_slice() else {
            return None;
        };
        let shape = LinuxLayout::new(copy.sequences, copy.layout, copy.kv_cache).ok()?;
        let set = self.target.gpus.known()?;
        let mut memory = self.memory.clone();
        let cards = match &mut memory {
            MemoryBudget::Gpu(card) => std::slice::from_mut(card),
            MemoryBudget::Split(cards) => cards.as_mut_slice(),
            MemoryBudget::Mac(_) | MemoryBudget::Copies(_) => return None,
        };
        if self.target.profile.instances != 1
            || cards.len() != set.used.len()
            || cards.len() != set.memory_total_mib.len()
            || cards.len() > MAX_SET_GPUS
        {
            return None;
        }
        for (i, card) in cards.iter_mut().enumerate() {
            let id = &set.used[i];
            let total_mib = set.memory_total_mib[i]?;
            let total = total_mib.checked_mul(MIB)?;
            if !valid_uuid(id)
                || !id.eq_ignore_ascii_case(&card.device_uuid)
                || card.available > total
            {
                return None;
            }
            let limit = set
                .limits
                .as_ref()
                .and_then(|limits| limits.limit_mib(id, Some(total_mib)));
            // Physical free memory can be much larger than the spending
            // limit. The allocator adds the reserve back for sizing only.
            let mut spendable = card.available.checked_sub(shape.reserve())?;
            if let Some(limit) = limit {
                let held = card.held?;
                let bytes = limit.checked_mul(MIB)?;
                spendable = spendable.min(bytes.checked_sub(held)?);
                *card = card.clone().with_limit(shape, bytes, held);
            }
            if *sample.peak_bytes.get(i)? > spendable
                || *sample.free_after_mix_mib.get(i)? > total_mib
            {
                return None;
            }
        }
        let evaluation = elastic::evaluate(self.plan, &memory).ok()?;
        let worker = if copy.layout == Layout::Shared && copy.sequences > 1 {
            LinuxLayout::shared(
                copy.sequences,
                copy.kv_cache,
                evaluation.pool_tokens.try_into().ok()?,
            )
            .ok()?
        } else {
            shape
        };
        let expected = self.target.llama_worker(set, worker)?;
        (expected.backend_revision == self.target.profile.backend_revision).then_some(memory)
    }
}

/// Retrieve only the measured allocation for this exact worker and plan.
/// An ordinary GPU restore never considers these entries.
pub fn read_plan(state_dir: &Path, probe: &PlanProbe<'_>) -> Option<PlanMeasurement> {
    let profile = &probe.target.profile;
    let digest = probe.plan.digest(profile);
    read_entries(state_dir, &profile.backend, &profile.model)
        .ok()?
        .into_iter()
        .find_map(|entry| {
            let Entry::Plan(value) = entry else {
                return None;
            };
            if value.measurement.profile != *profile
                || value.plan_digest != digest
                || value.primary_digest != probe.primary_digest
            {
                return None;
            }
            // A small change in headroom can leave the rounded pool
            // unchanged while the measured peak no longer fits.
            let memory = probe.checked_memory(&value.sample)?;
            value.matches(probe.plan, &memory).then_some(*value)
        })
}

/// Record an exact, measured plan after its recall and memory checks.
/// No live receipt is written. Failed probes and forecasts cannot qualify.
pub fn record_plan(
    state_dir: &Path,
    receipt: &CapacityReceipt,
    host_facts: &[HostFact],
    probe: &PlanProbe<'_>,
    rates: &Measurements,
    sample: PlanSample,
    proof: Option<Proof>,
) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "unverified capacity plan");
    let profile = &receipt.profile;
    let plan = probe.plan;
    let memory = &probe.checked_memory(&sample).ok_or_else(invalid)?;
    let candidate =
        elastic::Candidate::new(profile, plan.clone(), memory, rates).map_err(|_| invalid())?;
    if !candidate.validated() || receipt.validate().is_err() || profile != &probe.target.profile {
        return Err(invalid());
    }
    let set = probe.target.gpus.known().ok_or_else(invalid)?;
    let listed = listed_gpus(host_facts);
    if listed.len() != set.listed
        || set.used.iter().any(|uuid| {
            listed
                .iter()
                .filter(|(id, _)| id.as_ref().is_some_and(|id| id.eq_ignore_ascii_case(uuid)))
                .count()
                != 1
        })
    {
        return Err(invalid());
    }
    let used = if set.token().is_some() {
        set.used.iter().map(|id| lowercase_uuid(id)).collect()
    } else {
        Vec::new()
    };
    let allocation_digest = plan.validation_digest(profile, memory);
    let overlap = match (proof, sample.concurrency_validated) {
        (None, 1) => None,
        (Some(proof), 2..=16) => Some(
            proof
                .checked(&sample.run_id, &allocation_digest, probe.primary_digest)
                .ok_or_else(invalid)?,
        ),
        _ => return Err(invalid()),
    };
    let mut value = PlanMeasurement {
        measurement: Validation::new(receipt, host_facts, used),
        plan_digest: plan.digest(profile),
        allocation_digest,
        primary_digest: probe.primary_digest.into(),
        rates: Rates::measured(rates, sample.concurrency_validated).ok_or_else(invalid)?,
        overlap,
        pools: pools(candidate.evaluation()).ok_or_else(invalid)?,
        sample,
        evidence_digest: String::new(),
    };
    if !value.matches(plan, memory) {
        return Err(invalid());
    }
    value.evidence_digest = value.checksum();
    let entry = Entry::Plan(Box::new(value));
    entry.validate().map_err(|_| invalid())?;
    ReceiptGuard::acquire(state_dir)?.record(entry, true, host_facts)
}

fn is_default(entry: &Entry, current: &[HostFact]) -> bool {
    let base = entry.measurement();
    let profile = &base.profile;
    if base.host_facts != current
        || profile.instances != 1
        || profile
            .backend_revision
            .split(' ')
            .any(|w| w.starts_with("plan:") || w.starts_with("budget:"))
    {
        return false;
    }
    let listed = listed_gpus(current);
    if base.used_gpus.is_empty() {
        if listed.len() != 1 {
            return false;
        }
    } else if base.used_gpus.len() != listed.len()
        || !listed.iter().all(|(id, _)| {
            id.as_ref().is_some_and(|id| {
                base.used_gpus
                    .iter()
                    .any(|used| used.eq_ignore_ascii_case(id))
            })
        })
    {
        return false;
    }
    let Entry::Plan(plan) = entry else {
        return true;
    };
    let ordinary = CapacityPlan {
        copies: vec![CopySpec {
            memory: Memory::SsdPle,
            sequences: 1,
            staged_sequences: 1,
            layout: Layout::Shared,
            kv_cache: KvCache::F16,
            devices: None,
            role: Role::Any,
            on_demand: false,
            pool_tokens: None,
        }],
        sub_agents: None,
    };
    plan.plan_digest == ordinary.digest(profile)
}

/// Eviction protects the currently installed and applied receipts, which
/// can differ during an engine transition. A companion has its own digest.
fn protected(state: &Path, entries: &[Entry], current: &[HostFact]) -> io::Result<Vec<bool>> {
    let profile = &entries[0].measurement().profile;
    let mut keep = BTreeSet::new();
    let mut allocation = None;
    if let Some(current) = read_applied(state)?
        && current.backend == profile.backend
    {
        if current.model == profile.model {
            keep.extend(current.receipt_digest);
            allocation = current.worker.and_then(|w| w.allocation_digest);
        } else if let Some(model) = current
            .models
            .into_iter()
            .find(|m| m.model == profile.model)
        {
            keep.extend(model.receipt_digest);
            allocation = model.worker.and_then(|w| w.allocation_digest);
        }
    }
    if let ReceiptLookup::Matched(receipt) | ReceiptLookup::Stale { receipt, .. } =
        read_receipt(state, profile)
    {
        keep.insert(receipt.digest());
    }
    // Protect each weight tier's most recent default on the current
    // host. Row zero may itself come from a different host on a restore.
    // A subset, a budget or a custom child split cannot displace it.
    let mut defaults = BTreeSet::new();
    Ok(entries
        .iter()
        .map(|entry| {
            let row = entry.measurement();
            let default = is_default(entry, current)
                && defaults.insert((&row.profile.weights, matches!(entry, Entry::Plan(_))));
            // A pin may have no ordinary receipt. An exact allocation
            // remains in use even after a later probe refreshes its sample.
            let active = matches!(entry, Entry::Plan(plan)
                if allocation.as_ref() == Some(&plan.allocation_digest));
            default || active || keep.contains(&row.receipt_digest)
        })
        .collect())
}

/// On an ordinary receipt swap an unreadable launch record must neither
/// block publication nor permit eviction of unknown active measurements.
/// Return `None` to leave that optional history file as it was. The first
/// row is always the incoming entry, so explicit plan saves can fail loudly.
pub(super) fn encode(
    state: &Path,
    entries: Vec<Entry>,
    current: &[HostFact],
) -> io::Result<Option<Vec<u8>>> {
    let mut file = ValidationsFile {
        schema_version: VALIDATIONS_SCHEMA_VERSION,
        entries,
    };
    let mut keep = Vec::new();
    loop {
        if file.entries.len() <= VALIDATION_ENTRIES {
            // Validate the entire file before deciding whether size alone
            // requires eviction. Never discard older rows to hide bad input.
            let bytes = record_bytes(&file, usize::MAX, ValidationsFile::validate)?;
            if bytes.len() <= MAX_VALIDATIONS_BYTES {
                return Ok(Some(bytes));
            }
        }
        if keep.is_empty() {
            keep = match protected(state, &file.entries, current) {
                Err(_) if matches!(file.entries.first(), Some(Entry::Profile(_))) => {
                    return Ok(None);
                }
                result => result?,
            };
            keep[0] = true;
        }
        let Some(index) = keep.iter().rposition(|protected| !protected) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "protected capacity validations exceed the history limit",
            ));
        };
        keep.remove(index);
        file.entries.remove(index);
    }
}
