use super::*;
use crate::capacity::{
    AppliedCapacity, AppliedModel,
    elastic::{
        self, Basis, CapacityPlan, CopySpec, GpuMemory, KvCache, Layout, Measurements, Memory,
        MemoryBudget, Role,
    },
    plan::{LinuxLayout, MIB},
    probe::overlap::{Proof, Target, tests::scripted},
    write_applied,
};
use std::fs;

struct Probe {
    launch: Launch,
    plan: CapacityPlan,
    memory: MemoryBudget,
    rates: Measurements,
    sample: PlanSample,
    context: u64,
    primary: String,
}

impl Probe {
    fn new(n: u8, layout: Layout) -> Self {
        let both = [FIRST, SECOND];
        let mut launch = launch(&both, &both);
        let plan = CapacityPlan {
            copies: vec![CopySpec {
                memory: Memory::SsdPle,
                sequences: n,
                staged_sequences: n,
                layout,
                kv_cache: KvCache::F16,
                devices: None,
                role: Role::Any,
                on_demand: false,
                pool_tokens: None,
            }],
            sub_agents: None,
        };
        let memory = MemoryBudget::Split(
            both.map(|uuid| GpuMemory {
                device_uuid: uuid.into(),
                held: Some(0),
                available: 24_066 * MIB,
                intercept: 17_157_376_512 + 1_562 * MIB + 57_491_072,
                per_sequence: 66_158_592,
                kv_per_token: 25_600,
                compute_per_token: 1044,
                compute_per_sequence_token: 911,
                creep: 122 * MIB,
                kv_cache: KvCache::F16,
            })
            .into(),
        );
        let eval = elastic::evaluate(&plan, &memory).unwrap();
        let worker = if n > 1 && layout == Layout::Shared {
            LinuxLayout::shared(n, KvCache::F16, eval.pool_tokens as u32).unwrap()
        } else {
            LinuxLayout::new(n, layout, KvCache::F16).unwrap()
        };
        let set = launch.target.gpus.known().unwrap();
        launch.target.profile.backend_revision = launch
            .target
            .llama_worker(set, worker)
            .unwrap()
            .backend_revision;
        let profile = &launch.target.profile;
        let rates = Measurements {
            basis: Basis::Measured,
            validated_plan: Some(plan.validation_digest(profile, &memory)),
            validated_window: eval.largest_routable,
            full_context: None,
            static_rows: false,
            single_decode: 100.,
            baseline_decode: 100.,
            baseline_window: 184_320,
            prefill: 5000.,
            aggregate: (2..=n).map(|i| (i, f64::from(i) * 90.)).collect(),
        };
        let sample = PlanSample {
            run_id: "r1".into(),
            concurrency_validated: n.into(),
            free_after_mix_mib: vec![1100, worker.reserve() / MIB],
            peak_bytes: vec![22_000 * MIB; 2],
        };
        Self {
            launch,
            plan,
            memory,
            rates,
            sample,
            primary: crate::capacity::digest(&["configured primary"]),
            context: if layout == Layout::Fixed {
                eval.window_each
            } else {
                eval.pool_tokens
            },
        }
    }

    fn rebind(&mut self) {
        self.rates.validated_plan = Some(
            self.plan
                .validation_digest(&self.launch.target.profile, &self.memory),
        );
    }

    fn probe(&self) -> PlanProbe<'_> {
        PlanProbe {
            target: &self.launch.target,
            primary_digest: &self.primary,
            plan: &self.plan,
            memory: &self.memory,
        }
    }

    fn trial(&self) -> Option<Target<'_>> {
        let copy = &self.plan.copies[0];
        let shape = match copy.layout {
            Layout::Shared => {
                LinuxLayout::shared(copy.sequences, copy.kv_cache, self.context.try_into().ok()?)
                    .ok()?
            }
            Layout::Fixed => LinuxLayout::new(copy.sequences, copy.layout, copy.kv_cache).ok()?,
        };
        Some(Target {
            shape,
            backend_window: self.context,
            run_id: &self.sample.run_id,
            allocation_digest: self.rates.validated_plan.as_deref()?,
            primary_digest: &self.primary,
        })
    }

    fn proof(&self) -> Option<Proof> {
        scripted(self.trial()?)
    }

    fn record(&self, state: &Path) -> io::Result<()> {
        self.record_with(state, self.proof())
    }

    fn record_with(&self, state: &Path, proof: Option<Proof>) -> io::Result<()> {
        record_plan(
            state,
            &self.launch.receipt(self.context),
            &self.launch.facts,
            &self.probe(),
            &self.rates,
            self.sample.clone(),
            proof,
        )
    }

    fn read(&self, state: &Path) -> Option<PlanMeasurement> {
        read_plan(state, &self.probe())
    }
}

#[test]
fn matching_digests_cannot_substitute_for_the_measured_worker_shape() {
    let (_root, state) = temp_state();
    let probe = Probe::new(2, Layout::Fixed);
    probe.record(&state).unwrap();
    let original = probe.read(&state).unwrap();
    for issue in 0..3 {
        let mut trial = probe.trial().unwrap();
        match issue {
            0 => trial.shape.kv_cache = KvCache::Q8,
            1 => trial.shape = LinuxLayout::new(3, Layout::Fixed, KvCache::F16).unwrap(),
            // The measured input still fits the normal sizing tolerance.
            _ => trial.backend_window -= 1,
        }
        let proof = scripted(trial).unwrap();
        assert!(probe.record_with(&state, Some(proof)).is_err());
    }
    let shared = Probe::new(2, Layout::Shared);
    let mut trial = shared.trial().unwrap();
    trial.shape = LinuxLayout::new(2, Layout::Fixed, KvCache::F16).unwrap();
    let proof = scripted(trial).unwrap();
    assert!(shared.record_with(&state, Some(proof)).is_err());
    assert!(shared.read(&state).is_none());
    assert_eq!(probe.read(&state).unwrap(), original);
}

#[test]
fn concurrent_plans_need_same_run_and_preset_and_keep_every_rate() {
    let (_root, state) = temp_state();
    let mut p = Probe::new(4, Layout::Shared);
    p.rates.aggregate.insert(3, 241.56789012345678);
    assert!(p.record_with(&state, None).is_err());
    p.record(&state).unwrap();
    let saved = p.read(&state).unwrap();
    assert_eq!(saved.aggregate_decode(0), None);
    assert_eq!(saved.aggregate_decode(1), Some(p.rates.single_decode));
    assert_eq!(saved.aggregate_decode(3), Some(p.rates.aggregate[&3]));
    assert_eq!(saved.aggregate_decode(5), None);
    let proof = p.proof();
    let first = p.primary.clone();
    p.primary = crate::capacity::digest(&["different preset"]);
    assert!(p.read(&state).is_none());
    assert!(p.record_with(&state, proof).is_err());
    p.primary = first;
    p.sample.run_id = "other-run".into();
    let proof = p.proof();
    p.sample.run_id = "r1".into();
    assert!(p.record_with(&state, proof).is_err());
    let different = Probe::new(4, Layout::Fixed);
    assert!(p.record_with(&state, different.proof()).is_err());
    assert_eq!(p.read(&state).unwrap(), saved);
}

#[test]
fn refreshing_one_preset_preserves_another_at_the_same_allocation() {
    let (_root, state) = temp_state();
    let first = Probe::new(4, Layout::Shared);
    first.record(&state).unwrap();
    let saved = first.read(&state).unwrap();

    let mut other = Probe::new(4, Layout::Shared);
    other.primary = crate::capacity::digest(&["different preset"]);
    assert!(other.read(&state).is_none());
    other.record(&state).unwrap();
    other.rates.single_decode = 95.;
    other.record(&state).unwrap();

    let refreshed = other.read(&state).unwrap();
    assert_eq!(refreshed.allocation_digest, saved.allocation_digest);
    assert_eq!(refreshed.aggregate_decode(1), Some(95.));
    assert_eq!(first.read(&state).unwrap(), saved);
    assert_eq!(
        read_entries(&state, "llama.cpp", "qwen4-abliterated")
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn only_exact_plans_can_reuse_a_measured_allocation() {
    for (n, layout) in [(1, Layout::Shared), (2, Layout::Shared), (2, Layout::Fixed)] {
        let (_root, state) = temp_state();
        let mut p = Probe::new(n, layout);
        p.record(&state).unwrap();
        assert!(entries(&state).is_empty());
        assert!(p.launch.earlier(&state).restored().is_none());
        let original = p.read(&state).unwrap();
        assert_eq!(original.measurement.receipt(), p.launch.receipt(p.context));
        assert_eq!(original.sample, p.sample);
        let pool = if layout == Layout::Fixed {
            p.context * 2
        } else {
            p.context
        };
        assert_eq!(original.pools, [pool]);
        let load = p.plan.load_digest(&p.launch.target.profile);
        p.plan.sub_agents = Some(2);
        assert_eq!(load, p.plan.load_digest(&p.launch.target.profile));
        assert!(p.read(&state).is_none());
        assert!(p.record(&state).is_err());
        p.rebind();
        p.record(&state).unwrap();
        assert_ne!(p.read(&state).unwrap().plan_digest, original.plan_digest);
        p.plan.sub_agents = None;
        assert_eq!(p.read(&state).unwrap(), original);
        let ordinary = launch(&[FIRST, SECOND], &[FIRST]);
        ordinary.record(&state, &ordinary.receipt(131_072));
        assert_eq!(entries(&state).len(), 1);
        assert_eq!(p.read(&state).unwrap(), original);
        let saved = p.memory.clone();
        for change in 0..3 {
            p.memory = saved.clone();
            let MemoryBudget::Split(cards) = &mut p.memory else {
                unreachable!()
            };
            match change {
                0 => cards.reverse(),
                1 => cards[0].per_sequence += 1,
                _ => cards[0].available -= 1024 * MIB,
            }
            assert!(p.read(&state).is_none());
        }
        p.memory = saved;
        p.plan.copies[0].kv_cache = KvCache::Q8;
        assert!(p.read(&state).is_none());
        let mut stored: Value = serde_json::from_slice(&fs::read(file(&state)).unwrap()).unwrap();
        stored["schema_version"] = 1.into();
        assert!(
            decode_history(
                &serde_json::to_vec(&stored).unwrap(),
                "llama.cpp",
                "qwen4-abliterated"
            )
            .is_err()
        );
    }
}

#[test]
fn incomplete_or_unrelated_samples_leave_the_last_good_measurement_intact() {
    let (_root, state) = temp_state();
    let valid = Probe::new(3, Layout::Shared);
    valid.record(&state).unwrap();
    let path = file(&state);
    let original = fs::read(&path).unwrap();
    for issue in 0..18 {
        let mut p = Probe::new(3, Layout::Shared);
        match issue {
            0 => p.rates.basis = Basis::Derived,
            1 => p.rates.prefill = f64::NAN,
            2 => p.rates.single_decode = 0.,
            3 => p.rates.baseline_decode = f64::INFINITY,
            4 => {
                p.rates.aggregate.remove(&3);
            }
            5 => p.sample.run_id = "r2".into(),
            6 => p.sample.concurrency_validated -= 1,
            7 => p.sample.free_after_mix_mib[1] -= 1,
            8 => p.sample.peak_bytes[0] = u64::MAX,
            9 => p.sample.free_after_mix_mib[1] = u64::MAX,
            10 => p.context -= 1,
            11 => p.launch.target.profile.instances = 2,
            12 => p
                .launch
                .target
                .profile
                .backend_revision
                .push_str(" plan:12345678"),
            13 => {
                p.launch.target.profile.backend_revision =
                    launch(&[FIRST, SECOND], &[FIRST, SECOND])
                        .target
                        .profile
                        .backend_revision
            }
            14 => p.rates.validated_window -= 1,
            15 => p.rates.static_rows = true,
            16 => p.launch.target.profile.ple_ssd_offload = true,
            _ => {
                let MemoryBudget::Split(cards) = &mut p.memory else {
                    unreachable!()
                };
                cards.reverse();
            }
        }
        p.rebind();
        assert!(p.record(&state).is_err(), "issue {issue}");
        assert_eq!(fs::read(&path).unwrap(), original);
    }
    let guard = ReceiptGuard::acquire(&state).unwrap();
    assert_eq!(
        valid.record(&state).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(guard);
    let mut changed: Value = serde_json::from_slice(&original).unwrap();
    changed["entries"][0]["sample"]["peak_bytes"][0] = 1234.into();
    for bytes in [
        serde_json::to_vec(&changed).unwrap(),
        br#"{"schema_version":3}"#.to_vec(),
        vec![b'x'; OLD_BYTES + 1],
        vec![b'x'; MAX_LATER_VALIDATIONS_BYTES + 1],
    ] {
        fs::write(&path, &bytes).unwrap();
        assert!(valid.read(&state).is_none());
        assert!(valid.record(&state).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn count_and_byte_eviction_retain_the_live_installed_and_default_measurements() {
    for (heavy, pinned) in [(false, false), (true, false), (false, true), (true, true)] {
        let (_root, state) = temp_state();
        let p = Probe::new(1, Layout::Shared);
        let default = p.launch.receipt(262_144);
        p.launch.record(&state, &default);
        p.record(&state).unwrap();
        let default_plan = p.read(&state).unwrap();

        let active = Probe::new(2, Layout::Fixed);
        active.record(&state).unwrap();
        let active_row = active.read(&state).unwrap();
        let applied = AppliedCapacity {
            schema_version: crate::capacity::CAPACITY_RECORD_SCHEMA_VERSION,
            applied_at_ms: MEASURED_AT,
            backend: "llama.cpp".into(),
            model: "qwen4-abliterated".into(),
            receipt_digest: Some(active_row.measurement.receipt_digest.clone()),
            worker: None,
            context_tokens: active.context,
            instances: 1,
            automatic: true,
            reason: "measured".into(),
            gpus: Vec::new(),
            models: Vec::new(),
        };
        // A pin may use an allocation with no ordinary applied receipt.
        // Keep its refreshed measurement even when the sample changes.
        let applied = if pinned {
            let layout = LinuxLayout::new(2, Layout::Fixed, KvCache::F16).unwrap();
            let mut launch = applied.on_worker(layout, crate::capacity::digest(&["preset"]));
            launch.receipt_digest = None;
            launch.automatic = false;
            launch.worker.as_mut().unwrap().allocation_digest =
                Some(active_row.allocation_digest.clone());
            launch
        } else {
            applied
        };
        let applied = if heavy {
            let companion = AppliedModel {
                model: applied.model.clone(),
                receipt_digest: applied.receipt_digest.clone(),
                worker: applied.worker.clone(),
                context_tokens: active.context,
                instances: 1,
                automatic: applied.automatic,
                reason: "measured".into(),
            };
            AppliedCapacity {
                model: "qwen4-standard".into(),
                receipt_digest: None,
                worker: None,
                ..applied
            }
            .serving(vec![companion])
        } else {
            applied
        };
        write_applied(&state, &applied).unwrap();
        let active_row = if pinned {
            let mut receipt = active.launch.receipt(active.context);
            receipt.measured_at_ms += 1;
            record_plan(
                &state,
                &receipt,
                &active.launch.facts,
                &active.probe(),
                &active.rates,
                active.sample.clone(),
                active.proof(),
            )
            .unwrap();
            let refreshed = active.read(&state).unwrap();
            assert_ne!(
                refreshed.measurement.receipt_digest,
                active_row.measurement.receipt_digest
            );
            assert_eq!(refreshed.allocation_digest, active_row.allocation_digest);
            refreshed
        } else {
            active_row
        };
        let pair = [FIRST, SECOND];
        let installed = launch(&pair, &[SECOND]);
        let live = installed.measure(&state, 131_072);
        installed.record(&state, &live);
        let other = launch(&pair, &[FIRST]);
        let oldest = other.receipt(184_320);
        other.record(&state, &oldest);
        let mut capped = launch(&pair, &pair);
        capped
            .target
            .profile
            .backend_revision
            .push_str(" budget:12345678");
        capped.record(&state, &capped.receipt(131_072));

        // Insert stale measurements. The launch still has the original
        // driver and the default still covers both unbudgeted cards.
        let count = if heavy { 12 } else { 32 };
        for n in 0..count {
            let mut stale = launch_on(
                &host_on(&pair, &format!("other-{n}")),
                &pair,
                &[FIRST],
                None,
            );
            if heavy {
                stale
                    .facts
                    .extend((0..26).map(|i| HostFact::new(format!("extra.{i}"), "v".repeat(1024))));
                stale.target.profile.host = fingerprint(&stale.facts);
            }
            p.launch
                .record_replaced(&state, &stale.receipt(200_000 + n), &stale);
        }
        let rows = entries(&state);
        assert!(rows.iter().any(|e| e.receipt() == default));
        assert!(rows.iter().any(|e| e.receipt() == live));
        assert!(!rows.iter().any(|e| e.receipt() == oldest));
        assert_eq!(rows[0].context_tokens, 200_000 + count - 1);
        assert_eq!(active.read(&state).unwrap(), active_row);
        assert_eq!(p.read(&state).unwrap(), default_plan);
        let len = fs::metadata(file(&state)).unwrap().len() as usize;
        assert!(len <= MAX_VALIDATIONS_BYTES);
        if heavy {
            assert!(len > OLD_BYTES);
            assert!(rows.len() + 2 < VALIDATION_ENTRIES);
        } else {
            assert_eq!(rows.len() + 2, VALIDATION_ENTRIES);
        }
    }
}

#[test]
fn canonical_card_case_and_missing_device_identity() {
    let (_root, state) = temp_state();
    let mut p = Probe::new(1, Layout::Shared);
    let uppercase = FIRST.to_ascii_uppercase();
    let only = [uppercase.as_str()];
    p.launch = launch(&only, &only);
    let MemoryBudget::Split(cards) = &p.memory else {
        unreachable!()
    };
    p.memory = MemoryBudget::Gpu(cards[0].clone());
    p.sample.peak_bytes.truncate(1);
    p.sample.free_after_mix_mib.truncate(1);
    p.rebind();
    p.record(&state).unwrap();
    assert!(p.read(&state).is_some());
    let MemoryBudget::Gpu(card) = &mut p.memory else {
        unreachable!()
    };
    card.device_uuid = SECOND.into();
    p.rebind();
    assert!(p.record(&state).is_err());
    assert!(p.read(&state).is_none());
}

#[test]
fn an_unreadable_launch_keeps_full_history_without_blocking_receipt_swaps() {
    let (_root, state) = temp_state();
    let both = [FIRST, SECOND];
    let mut measurements = Vec::new();
    let mut original = Vec::new();
    let facts = launch(&both, &both).facts;
    for id in ["qwen4-abliterated", "qwen4-standard"] {
        for n in 1..VALIDATION_ENTRIES {
            let mut old = launch_on(&host_on(&both, &format!("older-{n}")), &both, &both, None);
            old.target.profile.model = id.into();
            old.record(&state, &old.receipt(131_072));
        }
        let mut pair = launch(&both, &both);
        pair.target.profile.model = id.into();
        pair.record(&state, &pair.receipt(262_144));
        let mut first = launch(&both, &[FIRST]);
        first.target.profile.model = id.into();
        first.measure(&state, 184_320);
        let earlier = pair.earlier(&state);
        assert!(earlier.keep.is_some() && earlier.restored().is_some());
        measurements.push((pair.target, earlier));
        let path = state.join("capacity").join(file_name("llama.cpp", id));
        original.push((path.clone(), fs::read(path).unwrap()));
    }
    fs::write(state.join("capacity/applied.json"), b"{").unwrap();
    assert!(Probe::new(2, Layout::Fixed).record(&state).is_err());
    let another = launch(&both, &[SECOND]);
    another.record(&state, &another.receipt(184_320));
    assert_eq!(fs::read(&original[0].0).unwrap(), original[0].1);
    let guard = ReceiptGuard::acquire(&state).unwrap();
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    guard.apply_inventory(&measurements, &facts).unwrap();
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    for (target, earlier) in &measurements {
        guard.apply_earlier(target, &facts, earlier).unwrap();
    }
    for (target, earlier) in measurements {
        assert_eq!(target.lookup(&state), earlier.lookup);
    }
    for (path, before) in original {
        // Linux commits both history edits together. The single-receipt
        // path can refresh an existing profile without evicting anything.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        assert_eq!(fs::read(path).unwrap(), before);
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let old: Value = serde_json::from_slice(&before).unwrap();
            let new: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert_eq!(old["entries"].as_array().unwrap().len(), VALIDATION_ENTRIES);
            assert_eq!(
                &old["entries"].as_array().unwrap()[1..],
                &new["entries"].as_array().unwrap()[1..]
            );
        }
    }
}

#[test]
fn reusing_a_split_still_requires_the_physical_reserve_on_each_card() {
    let (_root, state) = temp_state();
    let mut p = Probe::new(2, Layout::Shared);
    let shape = LinuxLayout::new(2, Layout::Shared, KvCache::F16).unwrap();
    p.sample.peak_bytes[1] = 24_066 * MIB - shape.reserve();
    p.record(&state).unwrap();
    let saved = p.read(&state).unwrap();
    let MemoryBudget::Split(cards) = &mut p.memory else {
        unreachable!()
    };
    cards[1].available -= 1;
    p.rebind();
    assert_eq!(
        p.rates.validated_plan.as_ref(),
        Some(&saved.allocation_digest)
    );
    assert!(p.read(&state).is_none());
    assert!(p.record(&state).is_err());
}

#[test]
fn a_smaller_pool_never_replaces_another_allocation_of_the_same_plan() {
    let (_root, state) = temp_state();
    let large = Probe::new(2, Layout::Fixed);
    large.record(&state).unwrap();
    let saved = large.read(&state).unwrap();
    let mut small = Probe::new(2, Layout::Fixed);
    let MemoryBudget::Split(cards) = &mut small.memory else {
        unreachable!()
    };
    cards[0].available -= 1024 * MIB;
    small.sample.peak_bytes[0] -= 1024 * MIB;
    let eval = elastic::evaluate(&small.plan, &small.memory).unwrap();
    assert!(eval.window_each < large.context);
    small.context = eval.window_each;
    small.rates.validated_window = eval.largest_routable;
    small.rebind();
    for _ in 0..2 {
        small.record(&state).unwrap();
    }
    assert_eq!(large.read(&state).unwrap(), saved);
    let second = small.read(&state).unwrap();
    assert_eq!(saved.plan_digest, second.plan_digest);
    assert_ne!(saved.allocation_digest, second.allocation_digest);
    assert_eq!(
        read_entries(&state, "llama.cpp", "qwen4-abliterated")
            .unwrap()
            .len(),
        2
    );
}

fn capped(total_mib: u64, percent: u8, held: u64) -> Probe {
    use crate::capacity::host::GpuChoice;
    let mut p = Probe::new(1, Layout::Shared);
    p.launch = launch(&[FIRST], &[FIRST]);
    let mut set = p.launch.target.gpus.known().unwrap().clone();
    set.memory_total_mib = vec![Some(total_mib)];
    let limits = GpuChoice::Budgets([(FIRST.to_owned(), percent)].into());
    let allowed = limits.limit_mib(FIRST, set.memory_total_mib[0]).unwrap() * MIB;
    set.limits = Some(limits);
    let shape = LinuxLayout::default();
    p.launch.target.profile.backend_revision = p
        .launch
        .target
        .llama_worker(&set, shape)
        .unwrap()
        .backend_revision;
    p.launch.target.gpus = GpuFacts::Known(set);
    let MemoryBudget::Split(cards) = &p.memory else {
        unreachable!()
    };
    let mut card = cards[0].clone();
    card.available = total_mib.checked_sub(held / MIB).unwrap() * MIB;
    card.held = Some(held);
    let bounded = MemoryBudget::Gpu(card.clone().with_limit(shape, allowed, held));
    let eval = elastic::evaluate(&p.plan, &bounded).unwrap();
    p.context = eval.pool_tokens;
    p.memory = MemoryBudget::Gpu(card);
    p.rates.validated_plan = Some(p.plan.validation_digest(&p.launch.target.profile, &bounded));
    p.rates.validated_window = eval.largest_routable;
    p.sample.peak_bytes = vec![allowed - held];
    p.sample.free_after_mix_mib = vec![total_mib - allowed / MIB];
    p
}

#[test]
fn a_gpu_cap_limits_charged_bytes_separately_from_physical_free_memory() {
    let (_root, state) = temp_state();
    let mut p = capped(24_564, 90, 256 * MIB);
    p.record(&state).unwrap();
    let saved = p.read(&state).unwrap();
    // One byte over budget must fail even though it fits the reserve.
    p.sample.peak_bytes[0] += 1;
    assert!(p.record(&state).is_err());
    assert_eq!(p.read(&state).unwrap(), saved);
    p.sample.peak_bytes[0] -= 1;
    let MemoryBudget::Gpu(card) = &mut p.memory else {
        unreachable!()
    };
    card.held = None;
    assert!(p.record(&state).is_err());
    assert!(p.read(&state).is_none());
}

#[test]
fn a_saved_peak_must_still_fit_when_the_rounded_pool_is_unchanged() {
    let (_root, state) = temp_state();
    let p = capped(24_564, 90, 256 * MIB);
    p.record(&state).unwrap();
    let saved = p.read(&state).unwrap();
    let less = capped(24_564, 90, 256 * MIB + 1);
    assert_eq!(less.rates.validated_plan, p.rates.validated_plan);
    assert!(less.read(&state).is_none());
    assert_eq!(p.read(&state).unwrap(), saved);
}

#[test]
fn physical_free_memory_can_exceed_the_sizing_limit() {
    let (_root, state) = temp_state();
    let mut p = capped(98_304, 22, 0);
    p.sample.peak_bytes = vec![21_000 * MIB];
    p.sample.free_after_mix_mib = vec![76_000];
    p.record(&state).unwrap();
    assert!(p.read(&state).is_some());
    p.sample.free_after_mix_mib[0] = 98_305;
    assert!(p.record(&state).is_err());
}
