//! Validate the fixed Linux layout in isolation and through the fake router.
//! No deployed launch accepts a record until independent replay is available.

mod authority;
use super::{KvCache, Layout, LinuxLayout, MIB, digest, plan};
use crate::{
    capacity::{
        CapacityProfile, CapacityTarget, LlamaSet, ReceiptLookup,
        host::{DetectedGpus, EligibilityOptions, HostFacts, LLAMA_GPU, gpu::valid_uuid},
        probe::SIZING_WINDOW_TOKENS,
        profile_file_stem,
        records::{read_record, record_bytes},
        validations::Earlier,
    },
    engine::{linux_provision, llama, llama_weights::GgufTier},
    settings::ManagedLlamaSettings,
};
use authority::Active;
use serde::{Deserialize, Serialize};
use std::{io, path::Path};

const MODEL: &str = "qwen4-abliterated";
const WINDOW: u32 = 262_144;
const OUTPUT: u32 = 32_768;
const CARD_MIB: u32 = 24_564;
const DEPTH_OUTPUT: u32 = 768;
const MAX_BYTES: usize = 16 * 1024;
const STALE: &str = "the Linux pair check does not match this launch";
const INVALID: &str = "the Linux pair check is incomplete";

/// Recompute this from the current launch. Never deserialize a launch
/// from a proposed record. Short revision words alone are insufficient.
pub(crate) struct Launch {
    binding: Binding,
    primary_digest: String,
    ordinary_digest: String,
    reserve_mib: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    profile: CapacityProfile,
    ordinary: String,
    devices: [String; 2],
    load: String,
    window: u32,
    output: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reviewed {
    pub revision: String,
    pub layout: LinuxLayout,
    pub primary_digest: String,
    pub ordinary_digest: String,
    pub profile: String,
    pub digest: String,
}

pub(crate) fn verified_worker(
    state: &Path,
    expected: &str,
    host: &HostFacts,
    inventory: &DetectedGpus,
    target: &CapacityTarget,
    resolved: &Earlier,
    limits: (u32, u32),
) -> Option<Reviewed> {
    if limits != (WINDOW, OUTPUT) {
        return None;
    }
    let worker = LinuxLayout::new(2, Layout::Fixed, KvCache::F16).ok()?;
    let launch = Launch::new(host, inventory, target, resolved, worker, limits.1)?;
    let (revision, _) = Active::reviewed(state, &launch, expected)?;
    Some(Reviewed {
        revision,
        layout: worker,
        primary_digest: launch.primary_digest,
        ordinary_digest: launch.ordinary_digest,
        profile: launch.binding.profile.digest(),
        digest: expected.to_owned(),
    })
}

impl Launch {
    pub(crate) fn new(
        host: &HostFacts,
        inventory: &DetectedGpus,
        target: &CapacityTarget,
        resolved: &Earlier,
        worker: LinuxLayout,
        output: u32,
    ) -> Option<Self> {
        // Use the exact launch resolution. A provisional floor has no
        // pair proof and may represent a different subset of the GPUs.
        if !target.automatic || resolved.floor.is_some() {
            return None;
        }
        let lookup = &resolved.lookup;
        let linux = host.linux()?;
        let driver = linux.driver.as_deref().filter(|s| !s.is_empty())?;
        let selection = LLAMA_GPU.select_all(
            &inventory.devices,
            inventory.details.as_deref(),
            EligibilityOptions::default(),
            &inventory.choice,
        );
        let [a, b] = selection.launched() else {
            return None;
        };
        if host.os != "linux"
            || host.arch != "x86_64"
            || linux.cpu.as_deref().is_none_or(str::is_empty)
            || linux.memory_total_kib? == 0
            || linux.gpus.len() != 2
            || inventory.devices.len() != 2
            || selection != inventory.selection
            || !selection.missing.is_empty()
            || a.device.uuid.eq_ignore_ascii_case(&b.device.uuid)
            || selection.launched().iter().any(|gpu| {
                let card = &gpu.device;
                gpu.unqualified
                    || !valid_uuid(&card.uuid)
                    || card.name != "NVIDIA GeForce RTX 4090"
                    || card.compute_capability.as_deref() != Some("8.9")
                    || card.driver.as_deref() != Some(driver)
                    || card.memory_total_mib != Some(u64::from(CARD_MIB))
                    || !linux.gpus.iter().any(|kernel| {
                        kernel.model == card.name
                            && kernel
                                .uuid
                                .as_deref()
                                .is_some_and(|id| id.eq_ignore_ascii_case(&card.uuid))
                    })
            })
        {
            return None;
        }
        let model = quip_models::catalog::catalog_entry(MODEL)?;
        let backend = model.linux_candidate;
        let tier = GgufTier::setup(model);
        let settings = ManagedLlamaSettings {
            model: MODEL.into(),
            ..Default::default()
        };
        let facts = inventory.receipt_facts();
        if tier.id != "Q3_K_M"
            || backend.backend != "llama.cpp"
            || backend.backend_source_revision != "aa16847d7c49c1094d076dc8e1cdd2413b485a98"
            || backend.gguf_architecture != "qwen4exp"
            || worker != LinuxLayout::new(2, Layout::Fixed, KvCache::F16).ok()?
            || plan::PIPELINE_MODE != plan::PipelineMode::Off
            || *target != CapacityTarget::llama(&settings, tier, host, false, &facts)?
            || target
                .resolve_with_floor(lookup.clone(), resolved.floor)
                .limit
                != u64::from(WINDOW)
            || output != OUTPUT
        {
            return None;
        }
        // An unprobed conservative default may itself be measured as a
        // pair. Never treat an absent pair check as evidence of a pass.
        let ordinary = match lookup {
            ReceiptLookup::Missing => "unmeasured".into(),
            ReceiptLookup::Matched(base) if base.profile == target.profile => {
                base.validate().ok()?;
                base.digest()
            }
            _ => return None,
        };
        let devices = facts.known()?.split_devices()?;
        let layout = llama::GpuLayout::for_tier(model, tier.files, &devices).ok()?;
        let split = plan::plan_split(
            &devices,
            tier.files.weights_bytes.layer_layout?,
            tier.files.projector_bytes.gpu_resident,
            &plan::QWEN4_B13085_OVERHEAD,
            plan::PIPELINE_MODE,
            u64::from(model.mac_profile.context_tokens),
        );
        if split.counts != [20, 22] || split.static_ceiling? < 2 * u64::from(WINDOW) {
            return None;
        }
        let mut profile = target.profile.clone();
        profile.backend_revision =
            LlamaSet::for_layout(model, tier, &facts, &layout, worker).backend_revision;
        // Pin both possible launches to the same devices and limits before
        // staging. Never derive the fallback identity from the rejected router.
        let devices = [a.device.uuid.clone(), b.device.uuid.clone()];
        let primary_for = |shape| {
            llama::reviewed_primary_digest(
                MODEL,
                tier.files,
                &layout,
                shape,
                (WINDOW, output),
                &devices,
                driver,
            )
        };
        let primary = primary_for(worker)?;
        let ordinary_digest = primary_for(LinuxLayout::default())?;
        let load = digest(&[
            "linux-fixed-pair-v1",
            // Invalidate a qualification if dispatch, memory accounting
            // or acceptance rules change independently of the preset.
            "fixed-admission-v2",
            "fixed-reserve-v1",
            "fixed-replay-v3",
            &worker.load_digest(),
            &primary,
            &linux_provision::binary_identity(),
            &linux_provision::runtime_identity(),
            &llama::capacity_preset_digest(MODEL, tier.files, &layout, worker),
        ]);
        Some(Self {
            primary_digest: primary,
            ordinary_digest,
            binding: Binding {
                profile,
                ordinary,
                devices,
                load,
                window: WINDOW,
                output,
            },
            reserve_mib: worker.reserve().div_ceil(MIB).max(1088),
        })
    }

    /// The digest is supplied by independent replay. A candidate cannot
    /// select itself, including when a previous worker failed to start.
    pub(crate) fn saved(&self, state: &Path, expected: &str) -> Option<Record> {
        Some(Active::reviewed(state, self, expected)?.1)
    }
}

fn names() -> [String; 2] {
    let stem = profile_file_stem("llama.cpp", MODEL);
    [format!("pair-{stem}-0.json"), format!("pair-{stem}-1.json")]
}

/// The offline verifier examines raw events, task identities and timestamps.
/// Keep only its conclusions and bounded numeric observations here.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    schema_version: u32,
    binding: Binding,
    archive_sha256: String,
    measured_at_ms: u64,
    guarded_and_returned: bool,
    full_offload_verified: bool,
    worker_and_slot_identity_verified: bool,
    minimum_free_mib: [u32; 2],
    worker_swap_bytes: u64,
    mixed_recall_and_vision: bool,
    mixed_recall_tokens: u32,
    mixed_vision_tokens: u32,
    streamed_tool_verified: bool,
    short: [Throughput; 3],
    neighbour_cache_retained: bool,
    // Same continuing session and slot. Exclude shared prompt framing.
    returned_prefix_tokens: [u32; 2],
    min_warm_available_kib: u64,
    cold_available_kib: u64,
    peak_worker_anon_kib: u64,
    prefill_admission_ms: u32,
    unserved_root_first: bool,
    both_waiters_completed: bool,
    unserved_root_wait_ms: u32,
    queued_cancel_confirmed: bool,
    queued_cancel_sends: u32,
    active_cancellations: [Cancellation; 3],
    chat_after_idle_reload: bool,
    depth: [Depth; 2],
    ignore_eos: bool,
    distinct_prompts_and_markers: bool,
    joint_tokens: [u32; 2],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Throughput {
    solo_milli_tokens_per_second: u64,
    pair_milli_tokens_per_second: u64,
    joint_tokens: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cancellation {
    attempt: u64,
    sibling_completed: bool,
    old_ledger_closed: bool,
    drain_ms: u32,
    worker_replaced: bool,
    surviving_waiters_sent_once: bool,
    ambiguous_replays: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Depth {
    slot: u8,
    task: u64,
    counted: u32,
    uncached: u32,
    cached: u32,
    output: u32,
    four_ordered_markers_repeated_late: bool,
    compacted_or_overflowed: bool,
}

impl Depth {
    fn valid(&self) -> bool {
        // Reserve the 768-token decode. The benchmark may also leave
        // the standard 1024-token probe margin and its sizing tolerance.
        let largest = WINDOW - DEPTH_OUTPUT;
        let smallest = WINDOW - 1024 - SIZING_WINDOW_TOKENS as u32;
        self.counted == self.uncached
            && self.cached == 0
            && (smallest..=largest).contains(&self.uncached)
            && self.output == DEPTH_OUTPUT
            && self.four_ordered_markers_repeated_late
            && !self.compacted_or_overflowed
    }
}

impl Record {
    fn digest(&self) -> String {
        digest(&[
            "linux-pair-replay-v1",
            &serde_json::to_string(self).expect("pair record serializes"),
        ])
    }

    fn validate(&self, launch: &Launch, expected: &str) -> Result<(), &'static str> {
        if self.schema_version != 1 || self.binding != launch.binding || self.digest() != expected {
            return Err(STALE);
        }
        let mut solo = self
            .short
            .each_ref()
            .map(|s| s.solo_milli_tokens_per_second);
        let mut pair = self
            .short
            .each_ref()
            .map(|s| s.pair_milli_tokens_per_second);
        solo.sort_unstable();
        pair.sort_unstable();
        let mut attempts = self.active_cancellations.each_ref().map(|c| c.attempt);
        attempts.sort_unstable();
        if self.archive_sha256.len() != 64
            || !self
                .archive_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || self.archive_sha256.bytes().all(|b| b == b'0')
            || self.measured_at_ms == 0
            || !self.guarded_and_returned
            || !self.full_offload_verified
            || !self.worker_and_slot_identity_verified
            || self
                .minimum_free_mib
                .iter()
                .any(|&free| u64::from(free) < launch.reserve_mib || free > CARD_MIB)
            || self.worker_swap_bytes != 0
            || self.cold_available_kib < 18_109_162
            || self.min_warm_available_kib < 16 * 1024 * 1024
            || self.peak_worker_anon_kib == 0
            || !self.mixed_recall_and_vision
            || !(100_000..=131_072).contains(&self.mixed_recall_tokens)
            || !(9_936..=10_000).contains(&self.mixed_vision_tokens)
            || !self.streamed_tool_verified
            || solo[0] == 0
            || pair[0] == 0
            || pair[1] < solo[1]
            || self
                .short
                .iter()
                .any(|s| !(1..=OUTPUT).contains(&s.joint_tokens))
            || !self.neighbour_cache_retained
            || self
                .returned_prefix_tokens
                .iter()
                .any(|n| !(6_144..=WINDOW).contains(n))
            || !(1..3000).contains(&self.prefill_admission_ms)
            || !self.unserved_root_first
            || !self.both_waiters_completed
            || self.unserved_root_wait_ms >= 30_000
            || !self.queued_cancel_confirmed
            || self.queued_cancel_sends != 0
            || attempts[0] == attempts[1]
            || attempts[1] == attempts[2]
            || self.active_cancellations.iter().any(|c| {
                !c.sibling_completed
                    || !c.old_ledger_closed
                    || c.drain_ms < 10_000
                    || !c.worker_replaced
                    || !c.surviving_waiters_sent_once
                    || c.ambiguous_replays != 0
            })
            || !self.chat_after_idle_reload
            || !matches!([self.depth[0].slot, self.depth[1].slot], [0, 1] | [1, 0])
            || self.depth[0].task == self.depth[1].task
            || !self.depth.iter().all(Depth::valid)
            || !self.ignore_eos
            || !self.distinct_prompts_and_markers
            || self
                .joint_tokens
                .iter()
                .any(|n| !(256..DEPTH_OUTPUT).contains(n))
        {
            return Err(INVALID);
        }
        Ok(())
    }

    fn ours(&self) -> bool {
        let profile = &self.binding.profile;
        self.schema_version == 1 && profile.backend == "llama.cpp" && profile.model == MODEL
    }

    /// Rechecks have a dedicated destination. No caller-supplied
    /// pointer can allow a failed candidate to overwrite the active
    /// record. Repeating a stage is harmless, even after a restart.
    fn stage(&self, state: &Path, launch: &Launch, expected: &str) -> io::Result<()> {
        Active::stage(state, launch, expected, self)
    }
}

pub(crate) fn removal_files(
    directory: &crate::settings::filesystem::Directory,
    model: &str,
) -> Vec<String> {
    if model != MODEL {
        return Vec::new();
    }
    names()
        .into_iter()
        .filter(|name| {
            let Ok(Some(bytes)) = directory.read(name, MAX_BYTES) else {
                return false;
            };
            if name == &names()[0] {
                Active::owned(&bytes)
            } else {
                crate::capacity::records::decode_record::<Record>(&bytes, |_| Ok(()))
                    .is_ok_and(|record| record.ours())
            }
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests;
