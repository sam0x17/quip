//! Earlier capacity measurements of a managed llama.cpp profile, so that
//! choosing GPUs again costs no probe and adding a GPU does not drop an
//! automatic context to the conservative fallback.
//!
//! `<state>/capacity/<backend>-<model>.validations.json` keeps up to
//! [`VALIDATION_ENTRIES`] measurements, most recently recorded first, one per
//! ordinary profile or explicit plan, each with the host facts its profile's fingerprint
//! digests and the GPUs it used. A probe that applies a receipt records it,
//! and the receipt it replaces if that is not there yet, on a host that
//! lists more than one GPU or for a receipt with a GPU-set token; a host
//! that lists one GPU writes nothing new. A launch records a stale receipt
//! it carries over or floors from.
//!
//! When a launch finds no receipt for its profile, or a stale one, the first
//! of these that applies wins:
//!
//! 1. **Exact.** An entry for the profile is written back as its receipt,
//!    with ` (restored from the measurement of {date})` after its method.
//! 2. **Carry-over.** The stale receipt, or an entry, measured on the GPUs
//!    the launch uses while the host listed fewer, with the same binaries,
//!    preset, weights and every other host fact, is rewritten for the
//!    profile, with ` (carried over from the measurement of {date}; the
//!    host now lists more GPUs)`: another card in the machine does not
//!    change a measurement of the others.
//! 3. **Provisional floor.** As a carry-over, but measured on some of the
//!    GPUs the launch uses, with the preset this build writes for them. No
//!    receipt is written: an automatic context runs at that measurement, at
//!    most the static ceiling of the split across all of them, while it is
//!    above the fallback, until a probe measures them all.
//!
//! The file is owner-only, bounded and rejects unknown fields. A reader that
//! finds a higher `schema_version` neither uses nor rewrites it, whatever
//! its size or lists, so an older build never overwrites a later format;
//! earlier builds never open it. A later format keeps `schema_version` a
//! top-level number, which this build reads in a file of up to
//! [`MAX_LATER_VALIDATIONS_BYTES`]; it leaves a larger file alone, and one
//! larger than the original 32 KiB whose version it cannot read.

use super::{
    CapacityProbeReport, CapacityProfile, CapacityReceipt, CapacityTarget, HostFact,
    MINIMUM_RECEIPT_TOKENS, RECEIPT_DIRECTORY, ReceiptGuard, ReceiptLookup, SubsetFloor,
    bounded_text, fingerprint,
    fingerprint::valid_facts,
    host::{
        GpuSetFacts, LLAMA_GPU,
        choice::lowercase_uuid,
        gpu::valid_uuid,
        inventory::{set_token, split_gpu_token},
    },
    profile_file_stem, read_report,
    records::{RecordBytes, decode_record, read_record_bytes, record_bytes},
    stale::{legacy_fact, listed_gpus},
    utc_date,
};
use quip_types::TimestampMs;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, io, path::Path};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod inventory;
mod plans;
use plans::Entry;
pub use plans::{PlanMeasurement, PlanProbe, PlanSample, read_plan, record_plan};

/// The validations file's format version.
pub const VALIDATIONS_SCHEMA_VERSION: u32 = 2;
/// The validations file is never larger than this.
pub const MAX_VALIDATIONS_BYTES: usize = 256 * 1024;
const OLD_BYTES: usize = 32 * 1024;
const OLD_ENTRIES: usize = 8;
/// A reader learns the version of a file up to this size before this
/// format's limits apply, so a later format, which may hold more, is left
/// alone; a larger file is left alone unread.
pub const MAX_LATER_VALIDATIONS_BYTES: usize = 1024 * 1024;
/// Entries shared between ordinary measurements and checked plans.
pub const VALIDATION_ENTRIES: usize = 32;
/// A GPU set names at most this many GPUs, as `capacity.gpus` does.
const MAX_SET_GPUS: usize = 16;
const RESTORED: &str = " (restored from the measurement of ";
const CARRIED_OVER: &str = " (carried over from the measurement of ";

/// One earlier measurement: a receipt with the host facts behind its
/// profile's fingerprint and the GPUs it used.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Validation {
    /// [`CapacityProfile::digest`] of `profile`.
    pub profile_digest: String,
    pub profile: CapacityProfile,
    /// The facts `profile.host` digests.
    pub host_facts: Vec<HostFact>,
    /// The GPUs the measurement used, in CUDA order; empty for a profile
    /// without a GPU-set token. Only a single listed GPU can then be
    /// identified from `host_facts`.
    pub used_gpus: Vec<String>,
    pub context_tokens: u64,
    pub measured_at_ms: TimestampMs,
    pub method: String,
    /// [`CapacityReceipt::digest`] of the receipt the entry holds.
    pub receipt_digest: String,
}

impl Validation {
    /// The entry for `receipt`, measured on a host with `host_facts` and
    /// on the GPUs `used`.
    fn new(receipt: &CapacityReceipt, host_facts: &[HostFact], used: Vec<String>) -> Self {
        Self {
            profile_digest: receipt.profile.digest(),
            profile: receipt.profile.clone(),
            host_facts: host_facts.to_vec(),
            used_gpus: used,
            context_tokens: receipt.context_tokens,
            measured_at_ms: receipt.measured_at_ms,
            method: receipt.method.clone(),
            receipt_digest: receipt.digest(),
        }
    }

    /// The receipt the entry holds.
    pub fn receipt(&self) -> CapacityReceipt {
        CapacityReceipt::new(
            self.profile.clone(),
            self.context_tokens,
            self.measured_at_ms,
            self.method.clone(),
        )
    }

    fn validate(&self) -> Result<(), &'static str> {
        let receipt = self.receipt();
        receipt.validate()?;
        let unique: BTreeSet<String> = self.used_gpus.iter().map(|u| lowercase_uuid(u)).collect();
        // The receipt covers the GPU token, but the list used for carry-over
        // lives alongside it. Check the list in its original CUDA order.
        let (_, token) = split_gpu_token(&self.profile.backend_revision);
        let recorded = (!self.used_gpus.is_empty()).then(|| set_token(&self.used_gpus));
        if self.profile_digest != self.profile.digest()
            || self.receipt_digest != receipt.digest()
            || self.context_tokens < MINIMUM_RECEIPT_TOKENS
            || !valid_facts(&self.host_facts)
            || fingerprint(&self.host_facts) != self.profile.host
            || self.used_gpus.len() > MAX_SET_GPUS
            || unique.len() != self.used_gpus.len()
            || !self.used_gpus.iter().all(|uuid| valid_uuid(uuid))
            || recorded.as_deref() != token
            || !bounded_text(&self.method)
        {
            return Err("capacity validation entry is malformed");
        }
        Ok(())
    }
}

/// `<state>/capacity/<backend>-<model>.validations.json`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ValidationsFile {
    schema_version: u32,
    entries: Vec<Entry>,
}

impl ValidationsFile {
    fn validate(&self) -> Result<(), &'static str> {
        let limit = match self.schema_version {
            1 if self
                .entries
                .iter()
                .all(|entry| matches!(entry, Entry::Profile(_))) =>
            {
                OLD_ENTRIES
            }
            VALIDATIONS_SCHEMA_VERSION => VALIDATION_ENTRIES,
            _ => return Err("unsupported capacity validations schema"),
        };
        if self.entries.len() > limit {
            return Err("capacity validations have too many entries");
        }
        let digests: BTreeSet<_> = self.entries.iter().map(Entry::key).collect();
        if digests.len() != self.entries.len() {
            return Err("capacity validations name a profile twice");
        }
        self.entries.iter().try_for_each(Entry::validate)
    }
}

/// What the validations file holds for one backend and model.
#[derive(Debug)]
pub enum Stored {
    Missing,
    /// A later build's format, which this build neither uses nor rewrites.
    Newer(u32),
    /// A file larger than this format allows whose version this build
    /// cannot read, which it neither uses nor rewrites: this build never
    /// writes one, so it may be a later build's.
    Oversize,
    /// A conflicting or invalid version cannot authorize replacement.
    Ambiguous,
    /// An ordinary record may replace malformed data after a successful read.
    Unreadable(io::Error),
    Read(Vec<Validation>),
}

impl Stored {
    fn entries(self) -> Vec<Validation> {
        match self {
            Self::Read(entries) => entries,
            _ => Vec::new(),
        }
    }
}

fn file_name(backend: &str, model: &str) -> String {
    format!("{}.validations.json", profile_file_stem(backend, model))
}

/// Read ordinary validations of `backend` and `model` under `state_dir`.
/// Explicit plans need an exact allocation match through [`read_plan`].
///
/// The version comes first, so a later format is left alone whatever its
/// size or lists. Conflicting versions and large files with no readable
/// version are also left alone.
pub fn read_validations(state_dir: &Path, backend: &str, model: &str) -> Stored {
    match read_entries(state_dir, backend, model) {
        Ok(entries) => Stored::Read(entries.into_iter().filter_map(Entry::ordinary).collect()),
        Err(status) => status,
    }
}

fn read_entries(state_dir: &Path, backend: &str, model: &str) -> Result<Vec<Entry>, Stored> {
    let bytes = match read_record_bytes(
        &state_dir.join(RECEIPT_DIRECTORY),
        &file_name(backend, model),
        MAX_LATER_VALIDATIONS_BYTES,
    ) {
        Ok(RecordBytes::Read(bytes)) => bytes,
        Ok(RecordBytes::Missing) => return Err(Stored::Missing),
        Ok(RecordBytes::Oversize) => return Err(Stored::Oversize),
        Err(error) => return Err(Stored::Unreadable(error)),
    };
    #[derive(Deserialize)]
    struct Version {
        #[serde(default)]
        schema_version: u64,
    }
    match serde_json::from_slice::<Version>(&bytes) {
        Ok(Version { schema_version })
            if schema_version > u64::from(VALIDATIONS_SCHEMA_VERSION) =>
        {
            return Err(Stored::Newer(
                u32::try_from(schema_version).unwrap_or(u32::MAX),
            ));
        }
        Err(_) if bytes.len() > OLD_BYTES => return Err(Stored::Oversize),
        Err(error) if error.is_data() => return Err(Stored::Ambiguous),
        Ok(Version { schema_version: 0 }) if bytes.len() > OLD_BYTES => {
            return Err(Stored::Oversize);
        }
        _ => {}
    }
    decode_history(&bytes, backend, model).map_err(Stored::Unreadable)
}

fn decode_history(bytes: &[u8], backend: &str, model: &str) -> io::Result<Vec<Entry>> {
    let invalid = |message: &'static str| io::Error::new(io::ErrorKind::InvalidData, message);
    if bytes.len() > MAX_VALIDATIONS_BYTES {
        return Err(invalid("capacity validations exceed their size limit"));
    }
    // Apply the common text, list and depth limits. Decode the original
    // bytes so duplicate fields are also rejected during undo recovery.
    decode_record::<Value>(bytes, |_| Ok(()))?;
    let file: ValidationsFile = serde_json::from_slice(bytes)
        .map_err(|_| invalid("capacity validations have missing, unknown or invalid fields"))?;
    if file.schema_version == 1 && bytes.len() > OLD_BYTES {
        return Err(invalid("capacity validations exceed their size limit"));
    }
    if file.entries.iter().any(|entry| {
        let profile = &entry.measurement().profile;
        profile.backend != backend || profile.model != model
    }) {
        return Err(invalid(
            "capacity validations name another backend or model",
        ));
    }
    file.validate().map_err(invalid)?;
    Ok(file.entries)
}

/// On a host whose facts are `current`, record `receipt`, measured on a
/// host with `host_facts`, as the most recent earlier measurement of its
/// profile, or with `newest` false keep an entry already recorded for its
/// profile, as for a receipt being replaced. `used` names the GPUs a
/// receipt with a set token used, in CUDA order; without them, or when they
/// do not match the token, they are found among the GPUs `host_facts` list.
/// Nothing is written when `current` lists at most one GPU and the receipt
/// has no token, for facts that are not the ones its fingerprint digests,
/// for a receipt below the minimum, for a token whose GPUs cannot be found,
/// or over a later build's file.
pub fn record_validation(
    state_dir: &Path,
    current: &[HostFact],
    receipt: &CapacityReceipt,
    host_facts: &[HostFact],
    used: Option<&[String]>,
    newest: bool,
) -> io::Result<()> {
    let Some(entry) = measurement(current, receipt, host_facts, used) else {
        return Ok(());
    };
    ReceiptGuard::acquire(state_dir)?.record(entry, newest, current)
}

fn measurement(
    current: &[HostFact],
    receipt: &CapacityReceipt,
    host_facts: &[HostFact],
    used: Option<&[String]>,
) -> Option<Validation> {
    let (_, token) = split_gpu_token(&receipt.profile.backend_revision);
    if listed_gpus(current).len() <= 1 && token.is_none() {
        return None;
    }
    if receipt.validate().is_err()
        || receipt.context_tokens < MINIMUM_RECEIPT_TOKENS
        || !valid_facts(host_facts)
        || fingerprint(host_facts) != receipt.profile.host
    {
        return None;
    }
    let used = match token {
        None => Vec::new(),
        Some(token) => {
            let given = used
                .map(|used| used.iter().map(|uuid| lowercase_uuid(uuid)).collect())
                .filter(|used: &Vec<String>| set_token(used) == token);
            given.or_else(|| token_gpus(token, host_facts))?
        }
    };
    Some(Validation::new(receipt, host_facts, used))
}

impl ReceiptGuard {
    fn validation_state(&self) -> &Path {
        self.directory
            .path()
            .parent()
            .expect("capacity directory has a parent")
    }

    // Keep the read, merge and replacement under one inventory lock.
    fn record(
        &self,
        entry: impl Into<Entry>,
        newest: bool,
        current: &[HostFact],
    ) -> io::Result<()> {
        let state_dir = self.validation_state();
        let entry = entry.into();
        let profile = &entry.measurement().profile;
        let (backend, model) = (&profile.backend, &profile.model);
        let mut entries = match read_entries(state_dir, backend, model) {
            Err(Stored::Newer(_) | Stored::Oversize | Stored::Ambiguous) => {
                if matches!(entry, Entry::Plan(_)) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "cannot save a plan over an unsupported capacity history",
                    ));
                }
                return Ok(());
            }
            Err(Stored::Unreadable(error)) => {
                if matches!(entry, Entry::Plan(_)) || error.kind() != io::ErrorKind::InvalidData {
                    return Err(error);
                }
                Vec::new()
            }
            Err(Stored::Missing) => Vec::new(),
            Err(Stored::Read(_)) => unreachable!(),
            Ok(entries) => entries,
        };
        let name = file_name(backend, model);
        if !merge(&mut entries, entry, newest) {
            return Ok(());
        }
        let Some(bytes) = plans::encode(state_dir, entries, current)? else {
            return Ok(());
        };
        self.directory
            .write(&name, &bytes, || Ok(()))
            .map_err(super::settings_io)
    }
}

fn merge(entries: &mut Vec<Entry>, entry: impl Into<Entry>, newest: bool) -> bool {
    let entry = entry.into();
    if let Some(index) = entries
        .iter()
        .position(|stored| stored.key() == entry.key())
    {
        if !newest {
            return false;
        }
        entries.remove(index);
    }
    entries.insert(0, entry);
    true
}

/// The facts the report beside `receipt` holds for its host, when the
/// report was measured on that host.
pub fn report_facts(state_dir: &Path, receipt: &CapacityReceipt) -> Option<Vec<HostFact>> {
    let report = read_report(state_dir, &receipt.profile.backend, &receipt.profile.model)
        .ok()
        .flatten()?;
    facts_for(&report, &receipt.profile)
}

fn facts_for(report: &CapacityProbeReport, profile: &CapacityProfile) -> Option<Vec<HostFact>> {
    (report.profile.host == profile.host && report.facts_match_profile())
        .then(|| report.host_facts.clone())
}

/// What a launch uses in place of a missing or stale receipt, from
/// [`resolve`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Earlier {
    /// The receipt lookup to resolve the limits with: a receipt restored or
    /// carried over reads as matched; otherwise the lookup as it was.
    pub lookup: ReceiptLookup,
    /// The provisional floor of a measurement on fewer of the launch's
    /// GPUs.
    pub floor: Option<SubsetFloor>,
    /// When the effective lookup hides a missing or stale receipt, preserve
    /// the original lookup even if no report describes the stale host.
    replaced: Option<ReceiptLookup>,
    /// The selected measurement before normalizing its method or capping
    /// a provisional floor. Both can make distinct measurements look equal.
    source_digest: Option<String>,
    /// The receipt is carried over from a measurement on the same GPUs while
    /// the host listed fewer, not an earlier measurement of the profile.
    carried_over: bool,
    /// The stale receipt a launch records, with its host facts and GPUs:
    /// the one a restored receipt replaces, or the one a floor comes from.
    keep: Option<(CapacityReceipt, Vec<HostFact>, Vec<String>)>,
}

impl Earlier {
    fn unchanged(lookup: ReceiptLookup) -> Self {
        Self {
            lookup,
            floor: None,
            replaced: None,
            source_digest: None,
            carried_over: false,
            keep: None,
        }
    }

    /// Whether a receipt was restored or carried over.
    pub fn restored(&self) -> Option<&CapacityReceipt> {
        match &self.lookup {
            ReceiptLookup::Matched(receipt) if self.replaced.is_some() => Some(receipt),
            _ => None,
        }
    }

    /// Whether the receipt of [`Earlier::restored`] is carried over from a
    /// measurement on the same GPUs while the host listed fewer (rule 2),
    /// rather than restored from one of the profile itself (rule 1).
    pub fn carried_over(&self) -> bool {
        self.carried_over
    }
}

/// An earlier measurement as the rules compare it.
struct Candidate {
    profile: CapacityProfile,
    facts: Vec<HostFact>,
    /// The GPUs it used, in CUDA order, by lowercase UUID; never empty.
    used: Vec<String>,
    context_tokens: u64,
    measured_at_ms: TimestampMs,
    method: String,
    /// It is the stale receipt rather than an entry.
    stale: bool,
}

impl Candidate {
    fn of_entry(entry: &Validation) -> Option<Self> {
        let used = if entry.used_gpus.is_empty() {
            vec![lowercase_uuid(&legacy_fact(&entry.host_facts)?)]
        } else {
            entry
                .used_gpus
                .iter()
                .map(|uuid| lowercase_uuid(uuid))
                .collect()
        };
        Some(Self {
            profile: entry.profile.clone(),
            facts: entry.host_facts.clone(),
            used,
            context_tokens: entry.context_tokens,
            measured_at_ms: entry.measured_at_ms,
            method: entry.method.clone(),
            stale: false,
        })
    }

    fn of_stale(receipt: &CapacityReceipt, facts: Vec<HostFact>) -> Option<Self> {
        let (_, token) = split_gpu_token(&receipt.profile.backend_revision);
        let used = match token {
            None => vec![lowercase_uuid(&legacy_fact(&facts)?)],
            Some(token) => token_gpus(token, &facts)?,
        };
        Some(Self {
            profile: receipt.profile.clone(),
            facts,
            used,
            context_tokens: receipt.context_tokens,
            measured_at_ms: receipt.measured_at_ms,
            method: receipt.method.clone(),
            stale: true,
        })
    }

    fn receipt(&self) -> CapacityReceipt {
        CapacityReceipt::new(
            self.profile.clone(),
            self.context_tokens,
            self.measured_at_ms,
            self.method.clone(),
        )
    }
}

/// The launch the rules compare candidates with.
struct Current<'a> {
    target: &'a CapacityTarget,
    facts: &'a [HostFact],
    /// The GPUs the launch uses, in CUDA order, by lowercase UUID; `None`
    /// when they are not known.
    used: Option<Vec<String>>,
}

impl Current<'_> {
    /// Whether `candidate` differs from the launch only in the GPUs the host
    /// lists, the GPUs it used and the backend revision's GPU words, and
    /// every GPU it listed is still listed. `more` also requires the host to
    /// list more GPUs now.
    fn same_but_gpus(&self, candidate: &Candidate, more: bool) -> bool {
        let profile = &self.target.profile;
        let listed = |facts: &[HostFact]| -> Option<BTreeSet<String>> {
            listed_gpus(facts)
                .into_iter()
                .map(|(uuid, _)| uuid.as_deref().map(lowercase_uuid))
                .collect()
        };
        let (Some(before), Some(now)) = (listed(&candidate.facts), listed(self.facts)) else {
            return false;
        };
        candidate.profile.backend == profile.backend
            && super::plan_token(&candidate.profile.backend_revision)
                == super::plan_token(&profile.backend_revision)
            && candidate.profile.model == profile.model
            && candidate.profile.weights == profile.weights
            && candidate.profile.ple_ssd_offload == profile.ple_ssd_offload
            && self.target.instances.accepts(candidate.profile.instances)
            && candidate.context_tokens >= MINIMUM_RECEIPT_TOKENS
            && other_facts(&candidate.facts) == other_facts(self.facts)
            && before.is_subset(&now)
            && (!more || before.len() < now.len())
    }

    /// Rule 2: the same GPUs as the launch, while the host listed fewer.
    fn carries_over(&self, candidate: &Candidate) -> bool {
        let without_token = |revision: &str| split_gpu_token(revision).0;
        self.used.as_ref() == Some(&candidate.used)
            && self.same_but_gpus(candidate, true)
            && without_token(&candidate.profile.backend_revision)
                == without_token(&self.target.profile.backend_revision)
    }

    /// Rule 3: some of the launch's GPUs, with the preset this build writes
    /// for them, for an automatic context.
    fn floor(&self, candidate: &Candidate) -> Option<SubsetFloor> {
        let target = self.target;
        let set = target.gpus.known()?;
        // A validated subset cannot justify a floor on different budgets.
        if set.limits.is_some() {
            return None;
        }
        let used = self.used.as_ref()?;
        let subset: BTreeSet<&String> = candidate.used.iter().collect();
        if !target.automatic
            || subset.len() >= used.len()
            || !subset.iter().all(|uuid| used.contains(uuid))
            || !self.same_but_gpus(candidate, false)
        {
            return None;
        }
        // The subset in the launch's CUDA order, with each GPU's total.
        let (used, memory_total_mib) = set
            .used
            .iter()
            .zip(&set.memory_total_mib)
            .filter(|(uuid, _)| subset.contains(&lowercase_uuid(uuid)))
            .map(|(uuid, total)| (uuid.clone(), *total))
            .unzip();
        let subset_set = GpuSetFacts {
            limits: None,
            listed: set.listed,
            legacy: set.legacy.clone(),
            used,
            memory_total_mib,
        };
        let revision = target.llama_set(&subset_set)?.backend_revision;
        if split_gpu_token(&revision).0 != split_gpu_token(&candidate.profile.backend_revision).0 {
            return None;
        }
        // Check both ends of the projection. An unknown layout must
        // never borrow the ordinary worker's split ceiling.
        let launch = target.llama_set(set)?;
        if launch.backend_revision != target.profile.backend_revision {
            return None;
        }
        let tokens = candidate.context_tokens.min(launch.static_ceiling?);
        (tokens > target.fallback).then(|| SubsetFloor {
            tokens,
            measured_at_ms: candidate.measured_at_ms,
            gpus: u32::try_from(candidate.used.len()).unwrap_or(u32::MAX),
        })
    }
}

/// The host facts that are not about the GPUs, by name.
fn other_facts(facts: &[HostFact]) -> BTreeSet<(&str, &str)> {
    facts
        .iter()
        .filter(|fact| !fact.name.starts_with("gpu."))
        .map(|fact| (fact.name.as_str(), fact.value.as_str()))
        .collect()
}

/// The GPUs among those `facts` list whose set the backend revision word
/// `token` names, in CUDA order: qualified models first, then by UUID.
/// The word holds only a digest, so each set of its size is tried.
fn token_gpus(token: &str, facts: &[HostFact]) -> Option<Vec<String>> {
    let count: usize = token
        .strip_prefix("gpus:")?
        .split_once('-')?
        .0
        .parse()
        .ok()?;
    let mut listed: Vec<(bool, String)> = listed_gpus(facts)
        .into_iter()
        .filter_map(|(uuid, model)| {
            Some((
                !LLAMA_GPU.is_qualified_model(&model),
                lowercase_uuid(&uuid?),
            ))
        })
        .collect();
    listed.sort();
    if count == 0 || count > listed.len() || listed.len() > MAX_SET_GPUS {
        return None;
    }
    let uuids: Vec<String> = listed.into_iter().map(|(_, uuid)| uuid).collect();
    // Each set of `count` GPUs, by the positions it takes, in order.
    let mut positions: Vec<usize> = (0..count).collect();
    loop {
        let used: Vec<String> = positions.iter().map(|&at| uuids[at].clone()).collect();
        if set_token(&used) == token {
            return Some(used);
        }
        let last = (0..count)
            .rev()
            .find(|&slot| positions[slot] < uuids.len() - count + slot)?;
        positions[last] += 1;
        for slot in last + 1..count {
            positions[slot] = positions[slot - 1] + 1;
        }
    }
}

/// `method` with `suffix` in place of any suffix an earlier restore or
/// carry-over added, cut so the whole fits a receipt's method.
fn method_with(method: &str, suffix: &str) -> String {
    let base = [RESTORED, CARRIED_OVER]
        .iter()
        .filter_map(|marker| method.find(marker))
        .min()
        .map_or(method, |end| &method[..end]);
    let room = super::MAX_FIELD_BYTES.saturating_sub(suffix.len());
    let mut end = base.len().min(room);
    while !base.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &base[..end])
}

/// What a launch of `target` on a host with `host_facts` uses in place of
/// `lookup` when that is missing or stale (module docs). Reads only; a
/// launch writes what it uses with [`apply`]. The GPUs of a set that is
/// not known are never compared, so `lookup` is kept.
pub fn resolve(
    state_dir: &Path,
    target: &CapacityTarget,
    host_facts: &[HostFact],
    lookup: ReceiptLookup,
) -> Earlier {
    if !matches!(lookup, ReceiptLookup::Missing | ReceiptLookup::Stale { .. }) {
        return Earlier::unchanged(lookup);
    }
    let Some(set) = target.gpus.known() else {
        return Earlier::unchanged(lookup);
    };
    let profile = &target.profile;
    let entries = read_validations(state_dir, &profile.backend, &profile.model).entries();
    let stale = match &lookup {
        ReceiptLookup::Stale { receipt, .. } => {
            report_facts(state_dir, receipt).and_then(|facts| Candidate::of_stale(receipt, facts))
        }
        _ => None,
    };
    let keep = stale
        .as_ref()
        .map(|stale| (stale.receipt(), stale.facts.clone(), stale.used.clone()));
    let restore = |receipt: CapacityReceipt, carried_over, keep, digest| Earlier {
        lookup: ReceiptLookup::Matched(receipt),
        floor: None,
        replaced: Some(lookup.clone()),
        source_digest: Some(digest),
        carried_over,
        keep,
    };

    // 1. Exact.
    let digest = profile.digest();
    if let Some(entry) = entries.iter().find(|entry| entry.profile_digest == digest) {
        let method = method_with(
            &entry.method,
            &format!("{RESTORED}{})", utc_date(entry.measured_at_ms)),
        );
        let receipt = CapacityReceipt::new(
            profile.clone(),
            entry.context_tokens,
            entry.measured_at_ms,
            method,
        );
        return restore(receipt, false, keep, entry.receipt_digest.clone());
    }

    let current = Current {
        target,
        facts: host_facts,
        used: (!set.used.is_empty())
            .then(|| set.used.iter().map(|uuid| lowercase_uuid(uuid)).collect()),
    };
    let candidates: Vec<Candidate> = stale
        .into_iter()
        .chain(entries.iter().filter_map(Candidate::of_entry))
        .collect();

    // 2. Carry-over.
    if let Some(candidate) = candidates.iter().find(|c| current.carries_over(c)) {
        let method = method_with(
            &candidate.method,
            &format!(
                "{CARRIED_OVER}{}; the host now lists more GPUs)",
                utc_date(candidate.measured_at_ms)
            ),
        );
        let receipt = CapacityReceipt::new(
            profile.clone(),
            candidate.context_tokens,
            candidate.measured_at_ms,
            method,
        );
        return restore(receipt, true, keep, candidate.receipt().digest());
    }

    // 3. Provisional floor.
    for candidate in &candidates {
        if let Some(floor) = current.floor(candidate) {
            return Earlier {
                lookup,
                floor: Some(floor),
                replaced: None,
                source_digest: Some(candidate.receipt().digest()),
                carried_over: false,
                keep: keep.filter(|_| candidate.stale),
            };
        }
    }
    Earlier::unchanged(lookup)
}

impl ReceiptGuard {
    /// Validate every alias under one guard before applying any restores.
    /// Compare both the underlying lookup and the selected measurement.
    pub(crate) fn check_earlier(
        &self,
        target: &CapacityTarget,
        host_facts: &[HostFact],
        earlier: &Earlier,
    ) -> io::Result<()> {
        let state = self.validation_state();
        let current = resolve(state, target, host_facts, target.lookup(state));
        if &current != earlier {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "the capacity measurement changed during launch",
            ));
        }
        Ok(())
    }

    /// Recheck before the first write, including a history-only update.
    pub(crate) fn apply_earlier(
        &self,
        target: &CapacityTarget,
        host_facts: &[HostFact],
        earlier: &Earlier,
    ) -> io::Result<()> {
        self.check_earlier(target, host_facts, earlier)?;
        if let Some((receipt, facts, used)) = &earlier.keep
            && let Some(entry) = measurement(host_facts, receipt, facts, Some(used))
        {
            self.record(entry, false, host_facts)?;
        }
        if let Some(receipt) = earlier.restored() {
            self.write_receipt(receipt)?;
            let used = target.gpus.known().map(|set| set.used.as_slice());
            if let Some(entry) = measurement(host_facts, receipt, host_facts, used) {
                self.record(entry, true, host_facts)?;
            }
        }
        Ok(())
    }
}

/// Write what a launch of `target` on a host with `host_facts` uses from
/// `earlier`: the restored or carried-over receipt, recorded as the most
/// recent measurement, and the stale receipt it replaces or floors from.
/// A launch goes on with what it resolved whatever fails here, which the
/// daemon's log names.
pub fn apply(
    state_dir: &Path,
    target: &CapacityTarget,
    host_facts: &[HostFact],
    earlier: &Earlier,
) {
    if earlier.keep.is_none() && earlier.restored().is_none() {
        return;
    }
    if let Err(error) = ReceiptGuard::acquire(state_dir)
        .and_then(|guard| guard.apply_earlier(target, host_facts, earlier))
    {
        eprintln!("quip: could not save the earlier capacity measurement: {error}");
    }
}

#[cfg(test)]
pub(crate) mod tests;
