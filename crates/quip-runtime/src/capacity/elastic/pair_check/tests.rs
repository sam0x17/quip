use super::*;
use crate::capacity::host::{
    GpuChoice, GpuFacts, LinuxFacts, PlatformFacts,
    gpu::tests::{FIRST, SECOND, device},
    linux::KernelGpu,
};
use std::{fs, os::unix::fs::PermissionsExt};

fn resolved(host: &HostFacts, target: &CapacityTarget, lookup: ReceiptLookup) -> Earlier {
    let home = tempfile::tempdir().unwrap();
    crate::capacity::validations::resolve(home.path(), target, &host.fingerprint_facts(), lookup)
}

fn fixture() -> (HostFacts, DetectedGpus, CapacityTarget, LinuxLayout) {
    let card = "NVIDIA GeForce RTX 4090";
    let driver = "595.91.07";
    let host = HostFacts {
        os: "linux".into(),
        arch: "x86_64".into(),
        platform: PlatformFacts::Linux(LinuxFacts {
            memory_total_kib: Some(128 * 1024 * 1024),
            cpu: Some("test CPU".into()),
            gpus: [FIRST, SECOND]
                .into_iter()
                .map(|uuid| KernelGpu {
                    model: card.into(),
                    uuid: Some(uuid.into()),
                })
                .collect(),
            driver: Some(driver.into()),
        }),
    };
    let devices = [SECOND, FIRST]
        .map(|id| device(id, card, "8.9", 24_564, driver))
        .to_vec();
    let inventory = DetectedGpus {
        selection: LLAMA_GPU.select_all(
            &devices,
            None,
            EligibilityOptions::default(),
            &GpuChoice::All,
        ),
        devices,
        details: None,
        choice: GpuChoice::All,
    };
    let tier = GgufTier::setup(quip_models::catalog::catalog_entry(MODEL).unwrap());
    let target = CapacityTarget::llama(
        &ManagedLlamaSettings::default(),
        tier,
        &host,
        false,
        &inventory.receipt_facts(),
    )
    .unwrap();
    (
        host,
        inventory,
        target,
        LinuxLayout::new(2, Layout::Fixed, KvCache::F16).unwrap(),
    )
}

// Only the offline fixture supplies the replay digest here.
fn install_active(state: &Path, launch: &Launch, record: &Record) {
    let expected = record.digest();
    record.stage(state, launch, &expected).unwrap();
    Active::promote(state, launch, &expected, None).unwrap();
}

pub(crate) fn install_fixture(state: &Path, launch: Launch) -> String {
    let record = synthetic(&launch);
    let expected = record.digest();
    install_active(state, &launch, &record);
    expected
}

pub(super) fn checked() -> (Launch, Record) {
    let (host, inventory, target, worker) = fixture();
    let launch = Launch::new(
        &host,
        &inventory,
        &target,
        &resolved(&host, &target, ReceiptLookup::Missing),
        worker,
        OUTPUT,
    )
    .unwrap();
    let record = synthetic(&launch);
    (launch, record)
}

fn synthetic(launch: &Launch) -> Record {
    let reply = |slot| Depth {
        slot,
        task: u64::from(slot) + 2,
        counted: WINDOW - 1024,
        uncached: WINDOW - 1024,
        cached: 0,
        output: DEPTH_OUTPUT,
        four_ordered_markers_repeated_late: true,
        compacted_or_overflowed: false,
    };
    Record {
        schema_version: 1,
        binding: launch.binding.clone(),
        archive_sha256: "a".repeat(64),
        measured_at_ms: 42,
        guarded_and_returned: true,
        full_offload_verified: true,
        worker_and_slot_identity_verified: true,
        minimum_free_mib: [1088, 1088],
        worker_swap_bytes: 0,
        mixed_recall_and_vision: true,
        mixed_recall_tokens: 100_000,
        mixed_vision_tokens: 10_000,
        streamed_tool_verified: true,
        short: [120, 150, 180].map(|rate| Throughput {
            solo_milli_tokens_per_second: 150_000,
            pair_milli_tokens_per_second: rate * 1000,
            joint_tokens: 500,
        }),
        neighbour_cache_retained: true,
        returned_prefix_tokens: [8192, 8192],
        min_warm_available_kib: 16 * 1024 * 1024,
        cold_available_kib: 18_109_162,
        peak_worker_anon_kib: 8096,
        prefill_admission_ms: 2999,
        unserved_root_first: true,
        both_waiters_completed: true,
        unserved_root_wait_ms: 29_999,
        queued_cancel_confirmed: true,
        queued_cancel_sends: 0,
        active_cancellations: [1, 2, 3].map(|attempt| Cancellation {
            attempt,
            sibling_completed: true,
            old_ledger_closed: true,
            drain_ms: 10_000,
            worker_replaced: true,
            surviving_waiters_sent_once: true,
            ambiguous_replays: 0,
        }),
        chat_after_idle_reload: true,
        depth: [reply(0), reply(1)],
        ignore_eos: true,
        distinct_prompts_and_markers: true,
        joint_tokens: [256, 273],
    }
}

#[test]
fn pair_requires_the_exact_live_selection_and_worker() {
    let (host, inventory, target, worker) = fixture();
    let matches =
        |host: &HostFacts, inventory: &DetectedGpus, target: &CapacityTarget, worker, output| {
            Launch::new(
                host,
                inventory,
                target,
                &resolved(host, target, ReceiptLookup::Missing),
                worker,
                output,
            )
            .is_some()
        };
    assert!(matches(&host, &inventory, &target, worker, OUTPUT));
    let pinned = CapacityTarget::llama(
        &ManagedLlamaSettings {
            context_tokens: Some(WINDOW),
            ..Default::default()
        },
        GgufTier::setup(quip_models::catalog::catalog_entry(MODEL).unwrap()),
        &host,
        false,
        &inventory.receipt_facts(),
    )
    .unwrap();
    assert!(!matches(&host, &inventory, &pinned, worker, OUTPUT));
    for other in [
        LinuxLayout::default(),
        LinuxLayout::new(2, Layout::Shared, KvCache::F16).unwrap(),
        LinuxLayout::new(2, Layout::Fixed, KvCache::Q8).unwrap(),
        LinuxLayout::new(3, Layout::Fixed, KvCache::F16).unwrap(),
    ] {
        assert!(!matches(&host, &inventory, &target, other, OUTPUT));
    }
    assert!(!matches(&host, &inventory, &target, worker, OUTPUT - 1));
    for field in 0..10 {
        let mut changed = target.clone();
        match field {
            0 => changed.allow_partial_offload = true,
            1 => changed.gpus = GpuFacts::Unknown,
            2 => changed.profile.host.push('0'),
            3 => changed.profile.backend = "external".into(),
            4 => changed.profile.backend_revision.push('x'),
            5 => changed.profile.model.push('x'),
            6 => changed.profile.weights.push('x'),
            7 => changed.profile.instances = 2,
            8 => changed.fallback /= 2,
            _ => changed.profile.ple_ssd_offload = true,
        }
        assert!(!matches(&host, &inventory, &changed, worker, OUTPUT));
    }
    let mut changed = inventory.clone();
    changed.selection.used.reverse();
    assert!(!matches(&host, &changed, &target, worker, OUTPUT));
    let mut changed = inventory.clone();
    changed.devices[0].memory_total_mib = None;
    assert!(!matches(&host, &changed, &target, worker, OUTPUT));
    let mut changed = inventory.clone();
    changed.devices[0].uuid = changed.devices[1].uuid.clone();
    assert!(!matches(&host, &changed, &target, worker, OUTPUT));
    let mut changed = host.clone();
    changed.arch = "aarch64".into();
    assert!(!matches(&changed, &inventory, &target, worker, OUTPUT));
}

#[test]
fn changing_the_ordinary_receipt_invalidates_the_pair() {
    let (host, inventory, target, worker) = fixture();
    let bind = |lookup: &ReceiptLookup| {
        Launch::new(
            &host,
            &inventory,
            &target,
            &resolved(&host, &target, lookup.clone()),
            worker,
            OUTPUT,
        )
    };
    let receipt = |at, limit| {
        ReceiptLookup::Matched(crate::capacity::CapacityReceipt::new(
            target.profile.clone(),
            limit,
            at,
            "validation",
        ))
    };
    let limit = u64::from(WINDOW);
    let (launch, mut record) = checked();
    let measured = bind(&receipt(12, limit)).unwrap();
    let newer = bind(&receipt(13, limit)).unwrap();
    record.binding = measured.binding.clone();
    let proof = record.digest();
    assert!(record.validate(&measured, &proof).is_ok());
    assert!(record.validate(&launch, &proof).is_err());
    assert!(record.validate(&newer, &proof).is_err());
    assert!(bind(&receipt(12, limit / 2)).is_none());
    assert!(bind(&ReceiptLookup::Invalid("invalid".into())).is_none());
}

#[test]
fn every_trial_and_both_slots_must_pass_even_with_a_matching_digest() {
    let (launch, record) = checked();
    assert!(record.validate(&launch, &record.digest()).is_ok());
    let reject = |changed: Record| {
        assert!(changed.validate(&launch, &changed.digest()).is_err());
    };
    for field in 0..49 {
        let mut changed = record.clone();
        match field {
            0 => changed.schema_version += 1,
            1 => changed.archive_sha256.clear(),
            2 => changed.guarded_and_returned = false,
            3 => changed.full_offload_verified = false,
            4 => changed.minimum_free_mib[1] -= 1,
            5 => changed.worker_swap_bytes = 1,
            6 => changed.short[2].pair_milli_tokens_per_second = 1,
            7 => changed.short[0].joint_tokens = 0,
            8 => changed.neighbour_cache_retained = false,
            9 => changed.mixed_recall_and_vision = false,
            10 => changed.streamed_tool_verified = false,
            11 => changed.prefill_admission_ms = 3000,
            12 => changed.unserved_root_first = false,
            13 => changed.both_waiters_completed = false,
            14 => changed.unserved_root_wait_ms = 30_000,
            15 => changed.queued_cancel_sends = 1,
            16 => changed.active_cancellations[2].worker_replaced = false,
            17 => changed.active_cancellations[0].drain_ms -= 1,
            18 => changed.active_cancellations[1].ambiguous_replays = 1,
            19 => changed.active_cancellations[1].attempt = 1,
            20 => changed.chat_after_idle_reload = false,
            21 => changed.depth[0].slot = 1,
            22 => changed.depth[1].task = 2,
            23 => changed.distinct_prompts_and_markers = false,
            24 => changed.joint_tokens[0] = 255,
            25 => changed.joint_tokens[1] = DEPTH_OUTPUT,
            26 => changed.ignore_eos = false,
            27 => changed.worker_and_slot_identity_verified = false,
            28 => changed.queued_cancel_confirmed = false,
            29 => changed.binding.devices.reverse(),
            30 => changed.binding.output -= 1,
            31 => changed.binding.window /= 2,
            32 => changed.binding.load.push('x'),
            33 => changed.mixed_recall_tokens = 12,
            34 => changed.mixed_vision_tokens = 18,
            35 => changed.active_cancellations[1].sibling_completed = false,
            36 => changed.active_cancellations[2].old_ledger_closed = false,
            37 => changed.active_cancellations[0].surviving_waiters_sent_once = false,
            38 => changed.returned_prefix_tokens[0] = 500,
            39 => changed.returned_prefix_tokens[1] = WINDOW + 1,
            40 => changed.min_warm_available_kib -= 1,
            41 => changed.cold_available_kib -= 1,
            42 => changed.peak_worker_anon_kib = 0,
            43 => changed.mixed_recall_tokens = 99_999,
            44 => changed.mixed_recall_tokens = 131_073,
            45 => changed.mixed_vision_tokens = 9_935,
            46 => changed.mixed_vision_tokens = 10_001,
            47 => changed.prefill_admission_ms = 0,
            _ => changed.binding.profile.host.push('x'),
        }
        reject(changed);
    }
    for slot in 0..2 {
        for field in 0..7 {
            let mut changed = record.clone();
            let reply = &mut changed.depth[slot];
            match field {
                0 => reply.cached = 1,
                1 => reply.uncached -= 1,
                2 => reply.output -= 1,
                3 => reply.compacted_or_overflowed = true,
                4 => reply.four_ordered_markers_repeated_late = false,
                5 => {
                    reply.uncached = WINDOW - 1089;
                    reply.counted = reply.uncached;
                }
                _ => {
                    reply.uncached = u32::MAX;
                    reply.counted = reply.uncached;
                }
            }
            reject(changed);
        }
    }
}

#[test]
fn only_the_reviewed_record_round_trips_and_a_failed_recheck_preserves_it() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let (launch, record) = checked();
    let proof = record.digest();
    assert_eq!(launch.binding.devices, [FIRST, SECOND].map(String::from));
    assert!(launch.binding.profile.backend_revision.contains(" plan:"));
    assert!(launch.saved(state, &proof).is_none());
    install_active(state, &launch, &record);
    let path = state.join("capacity").join(names()[0].clone());
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let mut failed = record.clone();
    failed.joint_tokens[0] = 0;
    assert!(failed.stage(state, &launch, &failed.digest()).is_err());
    assert_eq!(launch.saved(state, &proof), Some(record.clone()));
    assert!(launch.saved(state, "").is_none());
    let mut forged = record.clone();
    forged.measured_at_ms += 1;
    fs::write(&path, serde_json::to_vec(&forged).unwrap()).unwrap();
    assert!(launch.saved(state, &proof).is_none());
    let mut incomplete = serde_json::to_value(&record).unwrap();
    incomplete["depth"] = serde_json::json!([]);
    fs::write(&path, serde_json::to_vec(&incomplete).unwrap()).unwrap();
    assert!(launch.saved(state, &proof).is_none());
    fs::write(&path, vec![b' '; MAX_BYTES + 1]).unwrap();
    assert!(launch.saved(state, &proof).is_none());
}

#[test]
fn a_floor_on_fewer_cards_never_implies_qualification_for_both() {
    let (host, inventory, target, worker) = fixture();
    let mut earlier = resolved(&host, &target, ReceiptLookup::Missing);
    earlier.floor = Some(crate::capacity::SubsetFloor {
        tokens: u64::from(WINDOW),
        measured_at_ms: 7,
        gpus: 1,
    });
    assert!(Launch::new(&host, &inventory, &target, &earlier, worker, OUTPUT).is_none());
}

#[test]
fn retirement_recognizes_only_our_current_model_and_schema() {
    use crate::settings::filesystem::Directory;
    let temp = tempfile::tempdir().unwrap();
    let (launch, record) = checked();
    install_active(temp.path(), &launch, &record);
    let folder = temp.path().join("capacity");
    let dir = Directory::open(&folder).unwrap().unwrap();
    assert_eq!(removal_files(&dir, MODEL), names());
    let [active, candidate] = names().map(|name| folder.join(name));
    let original: serde_json::Value = serde_json::from_slice(&fs::read(&active).unwrap()).unwrap();
    assert!(removal_files(&dir, "foreign").is_empty());
    for choice in 0..3 {
        let mut altered = record.clone();
        match choice {
            0 => altered.schema_version += 1,
            1 => altered.binding.profile.backend = "foreign".into(),
            _ => altered.binding.profile.model = "foreign".into(),
        }
        let mut envelope = original.clone();
        envelope["approved"] = serde_json::to_value(&altered).unwrap();
        fs::write(&active, serde_json::to_vec(&envelope).unwrap()).unwrap();
        fs::write(&candidate, serde_json::to_vec(&altered).unwrap()).unwrap();
        assert!(removal_files(&dir, MODEL).is_empty());
    }
    fs::write(&active, vec![0; MAX_BYTES + 1]).unwrap();
    assert!(removal_files(&dir, MODEL).is_empty());
    let mut disabled = original;
    disabled["approved"] = serde_json::Value::Null;
    fs::write(&active, serde_json::to_vec(&disabled).unwrap()).unwrap();
    assert_eq!(removal_files(&dir, MODEL), vec![names()[0].clone()]);
    disabled["schema"] = 2.into();
    fs::write(&active, serde_json::to_vec(&disabled).unwrap()).unwrap();
    assert!(removal_files(&dir, MODEL).is_empty());
}

#[test]
fn repeated_candidate_writes_preserve_the_last_accepted_binding() {
    use crate::settings::filesystem::Directory;

    let root = tempfile::tempdir().unwrap();
    let state = root.path();
    let (mut launch, old) = checked();
    let accepted = old.digest();
    install_active(state, &launch, &old);
    old.stage(state, &launch, &accepted).unwrap();
    let candidate = read_record::<Record>(&state.join("capacity"), &names()[1], MAX_BYTES, |r| {
        r.validate(&launch, &accepted)
    })
    .unwrap();
    assert_eq!(candidate, Some(old.clone()));
    let plain = launch.binding.clone();
    launch.binding.ordinary = format!("sha256:{}", "b".repeat(64));
    let mut next = synthetic(&launch);
    for instant in 43..=45 {
        next.measured_at_ms = instant;
        next.stage(state, &launch, &next.digest()).unwrap();
        assert!(launch.saved(state, &next.digest()).is_none());
        let proposed =
            read_record::<Record>(&state.join("capacity"), &names()[1], MAX_BYTES, |r| {
                r.validate(&launch, &next.digest())
            })
            .unwrap();
        assert_eq!(proposed, Some(next.clone()));
        assert!(launch.saved(state, &accepted).is_none());
        let previous = Launch {
            binding: plain.clone(),
            primary_digest: launch.primary_digest.clone(),
            ordinary_digest: launch.ordinary_digest.clone(),
            reserve_mib: launch.reserve_mib,
        };
        assert_eq!(previous.saved(state, &accepted), Some(old.clone()));
    }
    let folder = state.join("capacity");
    let dir = Directory::open(&folder).unwrap().unwrap();
    assert_eq!(removal_files(&dir, MODEL), names());
    let protected = folder.join(&names()[0]);
    let mut future = old;
    future.schema_version += 1;
    let bytes = serde_json::to_vec(&future).unwrap();
    fs::write(&protected, &bytes).unwrap();
    assert!(next.stage(state, &launch, &next.digest()).is_err());
    assert_eq!(fs::read(protected).unwrap(), bytes);
    assert_eq!(removal_files(&dir, MODEL), vec![names()[1].clone()]);
}

#[test]
fn an_approval_is_bound_to_one_revision_and_the_entire_reviewed_record() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let (host, inventory, target, _) = fixture();
    let earlier = resolved(&host, &target, ReceiptLookup::Missing);
    let (launch, record) = checked();
    install_active(state, &launch, &record);
    let digest = record.digest();
    let read = || {
        verified_worker(
            state,
            &digest,
            &host,
            &inventory,
            &target,
            &earlier,
            (WINDOW, OUTPUT),
        )
        .unwrap()
    };
    let review = read();
    let current = review.approval(state);
    assert!(current());
    let disabled = Active::disable(state, &review.revision).unwrap();
    assert!(!current());
    Active::promote(state, &launch, &digest, Some(&disabled)).unwrap();
    assert!(!current());
    let fresh = read();
    let current = fresh.approval(state);
    assert!(current());
    // Keep the revision unchanged but corrupt a trial observation.
    let path = state.join("capacity").join(&names()[0]);
    let mut envelope: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    envelope["approved"]["measured_at_ms"] = serde_json::json!(43);
    fs::write(&path, serde_json::to_vec(&envelope).unwrap()).unwrap();
    assert!(!current());
    fs::remove_file(&path).unwrap();
    assert!(!current());
}
