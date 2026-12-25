use super::*;
use crate::{
    capacity::{
        CAPACITY_RECORD_SCHEMA_VERSION, ContextCapacity, ProbeDecision,
        host::{
            GpuFacts, HostFacts, LinuxFacts, PlatformFacts,
            gpu::tests::{FIRST, SECOND, THIRD},
            linux::KernelGpu,
        },
        read_receipt, receipt_path,
        tests::state as temp_state,
        write_receipt, write_report,
    },
    engine::llama_weights::GgufTier,
    settings::ManagedLlamaSettings,
};
use std::{os::unix::fs::MetadataExt, path::PathBuf};

const RTX_4090: &str = "NVIDIA GeForce RTX 4090";
const DRIVER: &str = "595.91.07";
// 2026-12-09T00:00:00Z
const MEASURED_AT: TimestampMs = 1_796_774_400_000;
const METHOD: &str = "quip-probe v1 llama.cpp k=1: fixture; run r1";

/// A Linux host whose NVIDIA kernel module lists `uuids` as RTX 4090s
/// under `driver`.
pub(in crate::capacity) fn host_on(uuids: &[&str], driver: &str) -> HostFacts {
    HostFacts {
        os: "linux".into(),
        arch: "x86_64".into(),
        platform: PlatformFacts::Linux(LinuxFacts {
            memory_total_kib: Some(65_520_244),
            cpu: None,
            gpus: uuids
                .iter()
                .map(|uuid| KernelGpu {
                    model: RTX_4090.into(),
                    uuid: Some((*uuid).into()),
                })
                .collect(),
            driver: Some(driver.into()),
        }),
    }
}

/// A launch on a host that lists `listed`, all RTX 4090s of 24,564 MiB,
/// that uses `used`, with an optional context pin: its target and the
/// host's facts.
struct Launch {
    target: CapacityTarget,
    facts: Vec<HostFact>,
}

fn launch_on(host: &HostFacts, listed: &[&str], used: &[&str], context: Option<u32>) -> Launch {
    launch_tier(
        host,
        listed,
        used,
        context,
        quip_models::catalog::LINUX_WEIGHTS_QUANTIZATION,
    )
}

fn launch_tier(
    host: &HostFacts,
    listed: &[&str],
    used: &[&str],
    context: Option<u32>,
    id: &str,
) -> Launch {
    let managed = ManagedLlamaSettings {
        context_tokens: context,
        ..ManagedLlamaSettings::default()
    };
    let entry = quip_models::catalog::catalog_entry(&managed.model).unwrap();
    let set = GpuSetFacts {
        limits: None,
        listed: listed.len(),
        legacy: listed.iter().min().map(|uuid| (*uuid).into()),
        used: used.iter().map(|uuid| (*uuid).into()).collect(),
        memory_total_mib: vec![Some(24_564); used.len()],
    };
    let pinned =
        quip_models::catalog::find_tier(quip_models::catalog::linux_ladder(entry), id).unwrap();
    let target = CapacityTarget::llama(
        &managed,
        GgufTier {
            id: pinned.id,
            files: pinned.linux_files().unwrap(),
        },
        host,
        false,
        &GpuFacts::Known(set),
    )
    .unwrap();
    Launch {
        target,
        facts: host.fingerprint_facts(),
    }
}

fn launch(listed: &[&str], used: &[&str]) -> Launch {
    launch_on(&host_on(listed, DRIVER), listed, used, None)
}

impl Launch {
    fn receipt(&self, tokens: u64) -> CapacityReceipt {
        CapacityReceipt::new(self.target.profile.clone(), tokens, MEASURED_AT, METHOD)
    }

    /// Save a probe's measurement of `tokens` with its report, as the
    /// probe does, and return its receipt.
    fn measure(&self, state: &Path, tokens: u64) -> CapacityReceipt {
        let receipt = self.receipt(tokens);
        write_report(state, &report(&receipt, &self.facts)).unwrap();
        write_receipt(state, &receipt).unwrap();
        receipt
    }

    /// Record `receipt` as a probe that applied it does.
    fn record(&self, state: &Path, receipt: &CapacityReceipt) {
        let used = self.target.gpus.known().map(|set| set.used.as_slice());
        record_validation(state, &self.facts, receipt, &self.facts, used, true).unwrap();
    }

    /// Record `receipt`, measured on `before`, as a probe on this host that
    /// replaced it does.
    fn record_replaced(&self, state: &Path, receipt: &CapacityReceipt, before: &Launch) {
        record_validation(state, &self.facts, receipt, &before.facts, None, false).unwrap();
    }

    /// What this launch uses in place of its receipt, without writing.
    fn earlier(&self, state: &Path) -> Earlier {
        resolve(state, &self.target, &self.facts, self.target.lookup(state))
    }

    /// The limits this launch resolves, writing what it uses.
    fn launch(&self, state: &Path) -> ContextCapacity {
        let earlier = self.earlier(state);
        apply(state, &self.target, &self.facts, &earlier);
        self.target
            .resolve_with_floor(earlier.lookup, earlier.floor)
    }
}

/// The report a probe writes beside `receipt`, which holds the host facts.
pub(crate) fn report(receipt: &CapacityReceipt, facts: &[HostFact]) -> CapacityProbeReport {
    CapacityProbeReport {
        rows: None,
        schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
        run_id: "01a2b3c4-d5e6-7f80-9a1b-2c3d4e5f6071".into(),
        probe_version: 1,
        build: crate::build_identity().to_string(),
        measured_at_ms: receipt.measured_at_ms,
        duration_ms: 120_000,
        profile: receipt.profile.clone(),
        host_facts: facts.to_vec(),
        conditions: Default::default(),
        steps: Vec::new(),
        memory_model: None,
        vram_model: None,
        decision: ProbeDecision {
            context_tokens: receipt.context_tokens,
            output_tokens: 23_040,
            instances: 1,
            parallel: 1,
            quantization: None,
            ple_ssd_offload: false,
            limited_by: "fixture".into(),
            reasons: Vec::new(),
        },
        alternatives: Vec::new(),
        quantizations: Vec::new(),
        devices: Vec::new(),
        tensor_split: Vec::new(),
        pipeline: None,
    }
}

fn entries(state: &Path) -> Vec<Validation> {
    match read_validations(state, "llama.cpp", "qwen4-abliterated") {
        Stored::Read(entries) => entries,
        other => panic!("{other:?}"),
    }
}

fn file(state: &Path) -> PathBuf {
    state.join("capacity/llama.cpp-qwen4-abliterated.validations.json")
}

/// Entries round-trip privately, newest first and one per profile; the
/// file keeps the 32 most recently recorded. A receipt being replaced keeps
/// its entry, and the newest measurement of a profile replaces it. A host
/// that lists one GPU records nothing for a receipt without a set token.
#[test]
fn validations_round_trip_privately_and_keep_the_32_most_recent() {
    let (_root, state) = temp_state();
    let one = launch(&[FIRST], &[FIRST]);
    one.record(&state, &one.receipt(184_320));
    assert!(matches!(
        read_validations(&state, "llama.cpp", "qwen4-abliterated"),
        Stored::Missing
    ));

    // One distinct driver profile beyond the count limit.
    let launches: Vec<Launch> = (0..33)
        .map(|n| {
            let listed = [FIRST, SECOND];
            let driver = format!("595.91.{n:02}");
            launch_on(&host_on(&listed, &driver), &listed, &listed, None)
        })
        .collect();
    for (n, launch) in launches.iter().enumerate() {
        launch.record(&state, &launch.receipt(500_000 + n as u64));
    }
    let kept = entries(&state);
    assert_eq!(kept.len(), VALIDATION_ENTRIES);
    let tokens: Vec<u64> = kept.iter().map(|entry| entry.context_tokens).collect();
    assert_eq!(
        tokens,
        (1..33).rev().map(|n| 500_000 + n).collect::<Vec<_>>()
    );
    let newest = &kept[0];
    assert_eq!(newest.receipt(), launches[32].receipt(500_032));
    assert_eq!(
        newest.receipt_digest,
        launches[32].receipt(500_032).digest()
    );
    assert_eq!(newest.host_facts, launches[32].facts);
    assert_eq!(newest.used_gpus, [FIRST, SECOND]);
    assert_eq!(
        std::fs::metadata(file(&state)).unwrap().mode() & 0o777,
        0o600
    );

    // A replaced receipt keeps the entry its profile has; a newer
    // measurement of the profile replaces it and moves first.
    let older = &launches[3];
    let replaced = CapacityReceipt::new(older.target.profile.clone(), 400_000, 7, METHOD);
    older.record_replaced(&state, &replaced, older);
    assert_eq!(entries(&state), kept);
    older.record(&state, &replaced);
    let now = entries(&state);
    assert_eq!(now[0].receipt(), replaced);
    assert_eq!(now.len(), VALIDATION_ENTRIES);
    assert_eq!(
        now.iter()
            .filter(|entry| entry.profile_digest == replaced.profile.digest())
            .count(),
        1
    );

    // Facts that are not the ones the profile digests, and a receipt below
    // the minimum, are not recorded.
    let before = std::fs::read(file(&state)).unwrap();
    let other = launch(&[FIRST, SECOND, THIRD], &[FIRST]);
    other.record_replaced(&state, &launches[0].receipt(600_000), &other);
    launches[0].record(&state, &launches[0].receipt(1_000));
    assert_eq!(std::fs::read(file(&state)).unwrap(), before);
}

/// A file from a later build is neither used nor rewritten; one this build
/// cannot read is replaced by the next record.
#[test]
fn a_newer_validations_file_is_left_alone_and_an_unreadable_one_is_replaced() {
    let (_root, state) = temp_state();
    let pair = launch(&[FIRST, SECOND], &[FIRST, SECOND]);
    pair.record(&state, &pair.receipt(765_952));
    let mut value: Value = serde_json::from_slice(&std::fs::read(file(&state)).unwrap()).unwrap();
    value["schema_version"] = 3.into();
    value["pools"] = serde_json::json!([]);
    let newer = serde_json::to_vec(&value).unwrap();
    std::fs::write(file(&state), &newer).unwrap();
    assert!(matches!(
        read_validations(&state, "llama.cpp", "qwen4-abliterated"),
        Stored::Newer(3)
    ));
    pair.record(&state, &pair.receipt(700_000));
    assert_eq!(std::fs::read(file(&state)).unwrap(), newer);
    // Its entries restore nothing.
    let earlier = pair.earlier(&state);
    assert_eq!(earlier.lookup, ReceiptLookup::Missing);
    assert_eq!(earlier.restored(), None);

    std::fs::write(file(&state), b"{\"schema_version\": 1, \"entries\": [{").unwrap();
    assert!(matches!(
        read_validations(&state, "llama.cpp", "qwen4-abliterated"),
        Stored::Unreadable(_)
    ));
    pair.record(&state, &pair.receipt(700_000));
    assert_eq!(entries(&state).len(), 1);
    // An entry whose facts are not its profile's is refused by name.
    let mut value: Value = serde_json::from_slice(&std::fs::read(file(&state)).unwrap()).unwrap();
    value["entries"][0]["host_facts"][0]["value"] = "macos".into();
    std::fs::write(file(&state), serde_json::to_vec(&value).unwrap()).unwrap();
    match read_validations(&state, "llama.cpp", "qwen4-abliterated") {
        Stored::Unreadable(error) => {
            assert_eq!(error.to_string(), "capacity validation entry is malformed");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn changing_only_the_gpu_list_cannot_transfer_a_measurement() {
    let pair = [FIRST, SECOND];
    for (measured, changed) in [
        (launch(&pair, &pair), &[SECOND, FIRST][..]),
        (launch(&pair, &pair), &[][..]),
        (launch(&pair, &[SECOND]), &[FIRST][..]),
        (launch(&pair, &[FIRST]), &[SECOND][..]),
        (untagged(&host_on(&pair, DRIVER)), &[SECOND][..]),
    ] {
        let (_root, state) = temp_state();
        measured.record(&state, &measured.receipt(184_320));
        assert_eq!(entries(&state).len(), 1);
        let mut value: Value =
            serde_json::from_slice(&std::fs::read(file(&state)).unwrap()).unwrap();
        value["entries"][0]["used_gpus"] = serde_json::json!(changed);
        std::fs::write(file(&state), serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(matches!(
            read_validations(&state, "llama.cpp", "qwen4-abliterated"),
            Stored::Unreadable(_)
        ));
        let next = launch(&[FIRST, SECOND, THIRD], &[FIRST]);
        assert_eq!(next.earlier(&state).restored(), None);
    }
}

#[test]
fn a_temporary_device_query_gap_cannot_move_a_receipt_between_cards() {
    use crate::capacity::host::{
        EligibilityOptions, GpuChoice,
        gpu::tests::{FakeGpus, device},
    };
    let (_root, state) = temp_state();
    let host = host_on(&[FIRST, SECOND], DRIVER);
    let read = |missing: bool| {
        let mut first = device(FIRST, RTX_4090, "8.9", 24_564, DRIVER);
        if missing {
            first.compute_capability = None;
        }
        let inventory = FakeGpus {
            devices: vec![first, device(SECOND, RTX_4090, "8.9", 24_564, DRIVER)],
            details: Some(Vec::new()),
            ..FakeGpus::default()
        };
        let choice = if missing {
            GpuChoice::All
        } else {
            GpuChoice::listed([FIRST])
        };
        let options = EligibilityOptions::default();
        let live = GpuSetFacts::detect(&state, &host, &inventory, options, &choice).unwrap();
        let cached = GpuSetFacts::cached(&state, &host, options, &choice);
        assert_eq!(cached, GpuFacts::Known(live.facts()));
        let managed = ManagedLlamaSettings::default();
        let entry = quip_models::catalog::catalog_entry(&managed.model).unwrap();
        Launch {
            target: CapacityTarget::llama(&managed, GgufTier::setup(entry), &host, false, &cached)
                .unwrap(),
            facts: host.fingerprint_facts(),
        }
    };
    let second = read(true);
    let measured = second.measure(&state, 184_320);
    second.record(&state, &measured);
    assert_eq!(entries(&state)[0].used_gpus, [SECOND]);
    let first = read(false);
    assert_ne!(first.target.profile, second.target.profile);
    assert!(matches!(
        first.target.lookup(&state),
        ReceiptLookup::Stale { .. }
    ));
    assert_eq!(first.earlier(&state).restored(), None);
    std::fs::remove_file(receipt_path(&state, &measured.profile)).unwrap();
    assert_eq!(first.earlier(&state).restored(), None);
    assert!(second.earlier(&state).restored().is_some());
}

/// An older build chose the second card and left its identity out.
fn untagged(host: &HostFacts) -> Launch {
    let mut old = launch_on(host, &[FIRST, SECOND], &[SECOND], None);
    let revision = &mut old.target.profile.backend_revision;
    *revision = split_gpu_token(revision).0;
    old
}

#[test]
fn a_single_device_read_must_agree_with_the_host_uuid() {
    let (_root, state) = temp_state();
    let host = host_on(&[FIRST], DRIVER);
    let original = launch(&[FIRST], &[FIRST]);
    original.measure(&state, 184_320);
    let other = launch_on(&host, &[SECOND], &[SECOND], None);
    assert!(matches!(
        other.target.lookup(&state),
        ReceiptLookup::Stale { .. }
    ));
    assert_eq!(other.earlier(&state).restored(), None);
}

#[test]
fn an_old_measurement_cannot_identify_the_card_by_model_alone() {
    let pair = [FIRST, SECOND];
    let mut host = host_on(&pair, DRIVER);
    let PlatformFacts::Linux(linux) = &mut host.platform else {
        unreachable!()
    };
    linux.gpus[1].model = "NVIDIA RTX 6000 Ada Generation".into();
    let old = untagged(&host);
    let (_root, state) = temp_state();
    let receipt = old.measure(&state, 184_320);
    old.record(&state, &receipt);
    assert!(legacy_fact(&old.facts).is_none());
    for used in [&[FIRST][..], &[][..]] {
        let now = launch_on(&host, &pair, used, None);
        assert!(!matches!(
            now.target.lookup(&state),
            ReceiptLookup::Matched(_)
        ));
        assert_eq!(now.earlier(&state).restored(), None);
    }
}

#[test]
fn ambiguous_old_measurements_do_not_restore_carry_or_floor() {
    let pair = [FIRST, SECOND];
    let old = untagged(&host_on(&pair, DRIVER));
    for historical in [false, true] {
        let (_root, state) = temp_state();
        let receipt = old.measure(&state, 184_320);
        if historical {
            old.record(&state, &receipt);
            assert!(entries(&state)[0].used_gpus.is_empty());
            std::fs::remove_file(receipt_path(&state, &receipt.profile)).unwrap();
        }
        let more = [FIRST, SECOND, THIRD];
        for now in [
            launch(&pair, &[FIRST]),
            launch(&pair, &[SECOND]),
            launch(&pair, &[]),
            launch(&more, &[FIRST]),
            launch(&more, &[FIRST, THIRD]),
        ] {
            let prior = now.earlier(&state);
            assert!(!matches!(prior.lookup, ReceiptLookup::Matched(_)));
            assert_eq!((prior.restored(), prior.floor), (None, None));
        }
    }
}

/// A later format is left alone before this format's limits apply: one
/// larger than this format allows, or with a list longer than records
/// keep, is still a later build's file, which this build neither uses nor
/// rewrites. A file larger than this format allows whose version cannot be
/// read is left alone too, and so is one too large to read at all; only a
/// file that says it is this format, or an earlier one, is replaced.
#[test]
fn a_later_format_is_left_alone_whatever_its_size_or_lists() {
    let (_root, state) = temp_state();
    let pair = launch(&[FIRST, SECOND], &[FIRST, SECOND]);
    pair.record(&state, &pair.receipt(765_952));
    let recorded: Value = serde_json::from_slice(&std::fs::read(file(&state)).unwrap()).unwrap();
    let left_alone = |bytes: &[u8], expected: &str| {
        std::fs::write(file(&state), bytes).unwrap();
        let stored = format!(
            "{:?}",
            read_validations(&state, "llama.cpp", "qwen4-abliterated")
        );
        assert_eq!(stored, expected);
        pair.record(&state, &pair.receipt(700_000));
        assert_eq!(std::fs::read(file(&state)).unwrap(), bytes, "{expected}");
        let earlier = pair.earlier(&state);
        assert_eq!(earlier.lookup, ReceiptLookup::Missing);
        assert_eq!(earlier.restored(), None);
    };

    // Larger than this format's 256 KiB.
    let mut larger = recorded.clone();
    larger["schema_version"] = 3.into();
    larger["entries"][0]["memory"] = serde_json::json!(vec!["x".repeat(4_000); 66]);
    let larger = serde_json::to_vec(&larger).unwrap();
    assert!(larger.len() > MAX_VALIDATIONS_BYTES);
    left_alone(&larger, "Newer(3)");
    // A list longer than records keep.
    let mut long = recorded.clone();
    long["schema_version"] = 3.into();
    long["entries"][0]["pools"] = serde_json::json!(vec![1; 65]);
    let long = serde_json::to_vec(&long).unwrap();
    assert!(long.len() < MAX_VALIDATIONS_BYTES);
    left_alone(&long, "Newer(3)");
    // Too large to read its version.
    let mut unread = br#"{"schema_version": 3, "pad": ""#.to_vec();
    unread.resize(MAX_LATER_VALIDATIONS_BYTES + 1, b'x');
    left_alone(&unread, "Oversize");
    // Larger than this format allows, with a version that cannot be read.
    let mut unknown = recorded.clone();
    unknown["schema_version"] = "2".into();
    unknown["pad"] = "x".repeat(MAX_VALIDATIONS_BYTES).into();
    left_alone(&serde_json::to_vec(&unknown).unwrap(), "Oversize");

    // This format, larger than it allows, is replaced.
    let mut oversize = recorded;
    oversize["pad"] = "x".repeat(MAX_VALIDATIONS_BYTES).into();
    std::fs::write(file(&state), serde_json::to_vec(&oversize).unwrap()).unwrap();
    match read_validations(&state, "llama.cpp", "qwen4-abliterated") {
        Stored::Unreadable(error) => {
            assert_eq!(
                error.to_string(),
                "capacity validations exceed their size limit"
            );
        }
        other => panic!("{other:?}"),
    }
    pair.record(&state, &pair.receipt(700_000));
    assert_eq!(entries(&state)[0].context_tokens, 700_000);
}

/// Choosing GPUs again restores their measurement without a probe: the
/// entry for the profile is written back as its receipt, dated, and the
/// receipt it replaces is kept.
#[test]
fn an_earlier_measurement_of_the_profile_is_restored() {
    let (_root, state) = temp_state();
    let pair = launch(&[FIRST, SECOND], &[FIRST, SECOND]);
    let first = launch(&[FIRST, SECOND], &[FIRST]);
    let measured = pair.measure(&state, 765_952);
    pair.record(&state, &measured);
    // A later probe of GPU 0 alone replaced it.
    let alone = first.measure(&state, 184_320);
    first.record(&state, &alone);

    let earlier = pair.earlier(&state);
    let restored = CapacityReceipt::new(
        pair.target.profile.clone(),
        765_952,
        MEASURED_AT,
        format!("{METHOD} (restored from the measurement of 2026-12-09)"),
    );
    assert_eq!(earlier.restored(), Some(&restored));
    assert!(!earlier.carried_over());
    assert_eq!(earlier.lookup, ReceiptLookup::Matched(restored.clone()));
    assert_eq!(earlier.floor, None);
    // Resolving writes nothing; a launch does.
    assert!(matches!(
        pair.target.lookup(&state),
        ReceiptLookup::Stale { .. }
    ));
    let capacity = pair.launch(&state);
    assert_eq!(capacity.limit, 765_952);
    assert_eq!(capacity.cause(), "measured on 2026-12-09 across 2 GPUs");
    assert_eq!(
        pair.target.lookup(&state),
        ReceiptLookup::Matched(restored.clone())
    );
    let kept = entries(&state);
    assert_eq!(kept[0].receipt(), restored);
    assert!(kept.iter().any(|entry| entry.receipt() == alone));

    // Restoring it again keeps one suffix.
    first.launch(&state);
    assert_eq!(
        first.target.lookup(&state),
        ReceiptLookup::Matched({
            let mut receipt = alone.clone();
            receipt.method = format!("{METHOD} (restored from the measurement of 2026-12-09)");
            receipt
        })
    );
    pair.launch(&state);
    let ReceiptLookup::Matched(again) = pair.target.lookup(&state) else {
        panic!()
    };
    assert_eq!(again.method, restored.method);
}

/// A GPU added and left unchecked keeps the old GPU's measurement exactly:
/// it is carried over to the host that lists both. So is it when the new
/// GPU is unchecked after a probe of both replaced the receipt.
#[test]
fn a_measurement_carries_over_when_the_host_lists_more_gpus() {
    let (_root, state) = temp_state();
    let before = launch(&[FIRST], &[FIRST]);
    let measured = before.measure(&state, 327_680);
    // One listed GPU records nothing.
    before.record(&state, &measured);
    assert!(!file(&state).exists());

    let first = launch(&[FIRST, SECOND], &[FIRST]);
    assert!(matches!(
        first.target.lookup(&state),
        ReceiptLookup::Stale { .. }
    ));
    let carried = CapacityReceipt::new(
        first.target.profile.clone(),
        327_680,
        MEASURED_AT,
        format!(
            "{METHOD} (carried over from the measurement of 2026-12-09; the host now lists more \
             GPUs)"
        ),
    );
    let earlier = first.earlier(&state);
    assert_eq!(earlier.restored(), Some(&carried));
    assert!(earlier.carried_over());
    let capacity = first.launch(&state);
    assert_eq!(capacity.limit, 327_680);
    assert_eq!(capacity.cause(), "measured on 2026-12-09");
    assert_eq!(
        first.target.lookup(&state),
        ReceiptLookup::Matched(carried.clone())
    );
    let kept = entries(&state);
    assert_eq!(kept[0].receipt(), carried);
    assert_eq!(kept[1].receipt(), measured);
    assert_eq!(kept[1].host_facts, before.facts);
    assert!(kept[1].used_gpus.is_empty());

    // Both checked: the old measurement is a floor (below) until a probe
    // of both replaces the receipt, which records the one it replaced.
    std::fs::remove_file(file(&state)).unwrap();
    let pair = launch(&[FIRST, SECOND], &[FIRST, SECOND]);
    write_receipt(&state, &measured).unwrap();
    write_report(&state, &report(&measured, &before.facts)).unwrap();
    assert!(pair.launch(&state).floor.is_some());
    assert_eq!(entries(&state)[0].receipt(), measured);
    std::fs::remove_file(file(&state)).unwrap();
    let both = pair.measure(&state, 765_952);
    pair.record_replaced(&state, &measured, &before);
    pair.record(&state, &both);
    // Unchecking the new GPU carries the old measurement over again.
    let capacity = first.launch(&state);
    assert_eq!(capacity.limit, 327_680);
    assert_eq!(first.target.lookup(&state), ReceiptLookup::Matched(carried));
    // Checking it again restores the measurement of both.
    assert_eq!(pair.launch(&state).limit, 765_952);
}

/// Another driver, other memory or other binaries are another
/// measurement: nothing carries over and nothing floors.
#[test]
fn nothing_carries_over_when_another_fact_or_the_binaries_changed() {
    let host = |driver: &str, memory_kib: u64| {
        let mut host = host_on(&[FIRST], driver);
        if let PlatformFacts::Linux(linux) = &mut host.platform {
            linux.memory_total_kib = Some(memory_kib);
        }
        host
    };
    let first = launch(&[FIRST, SECOND], &[FIRST]);
    let pair = launch(&[FIRST, SECOND], &[FIRST, SECOND]);
    for before in [
        launch_on(&host("600.12.01", 65_520_244), &[FIRST], &[FIRST], None),
        launch_on(&host(DRIVER, 131_040_488), &[FIRST], &[FIRST], None),
    ] {
        let (_root, state) = temp_state();
        before.measure(&state, 184_320);
        for now in [&first, &pair] {
            let earlier = now.earlier(&state);
            assert_eq!((earlier.restored(), earlier.floor), (None, None));
            assert_eq!(now.launch(&state).limit, now.target.fallback);
        }
    }

    // A receipt from other binaries.
    let (_root, state) = temp_state();
    let before = launch(&[FIRST], &[FIRST]);
    let mut receipt = before.receipt(184_320);
    receipt.profile.backend_revision = receipt
        .profile
        .backend_revision
        .split(' ')
        .map(|word| {
            if word.starts_with("bin:") {
                "bin:00000000"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    write_report(&state, &report(&receipt, &before.facts)).unwrap();
    write_receipt(&state, &receipt).unwrap();
    for now in [&first, &pair] {
        let earlier = now.earlier(&state);
        assert_eq!((earlier.restored(), earlier.floor), (None, None));
    }
    // Without the report, the stale receipt's host is unknown.
    let (_root, state) = temp_state();
    write_receipt(&state, &before.receipt(184_320)).unwrap();
    assert_eq!(first.earlier(&state).restored(), None);
    assert_eq!(pair.earlier(&state).floor, None);
}

/// A measurement on some of the GPUs is a provisional floor for an
/// automatic context across all of them: at most the static ceiling of
/// their split, only above the fallback, never under a pin, and only when
/// this build writes the measured subset's preset.
#[test]
fn a_measurement_on_fewer_gpus_floors_an_automatic_context() {
    let before = launch(&[FIRST], &[FIRST]);
    let pair = launch(&[FIRST, SECOND], &[FIRST, SECOND]);
    let (_root, state) = temp_state();
    let measured = before.measure(&state, 327_680);
    let earlier = pair.earlier(&state);
    let floor = SubsetFloor {
        tokens: 327_680,
        measured_at_ms: MEASURED_AT,
        gpus: 1,
    };
    assert_eq!(earlier.floor, Some(floor));
    assert_eq!(earlier.restored(), None);
    assert!(!earlier.carried_over());
    assert!(matches!(earlier.lookup, ReceiptLookup::Stale { .. }));
    let capacity = pair.launch(&state);
    assert_eq!(capacity.limit, 327_680);
    assert_eq!(capacity.floor, Some(floor));
    assert!(!capacity.conservative());
    assert_eq!(
        capacity.reason(),
        "measured on 2026-12-09 on 1 GPU; provisional across 2 GPUs until a probe measures \
         them; configured 1,048,576"
    );
    assert_eq!(
        capacity.raise_hint(),
        "Raising it requires a capacity measurement or a context_tokens pin in the backend \
         settings."
    );
    // No receipt is written; the stale one is recorded, so its entry
    // floors as it did once the receipt is gone.
    assert_eq!(
        read_receipt(&state, &measured.profile),
        ReceiptLookup::Matched(measured.clone())
    );
    assert_eq!(entries(&state)[0].receipt(), measured);
    std::fs::remove_file(receipt_path(&state, &measured.profile)).unwrap();
    let earlier = pair.earlier(&state);
    assert_eq!(
        (earlier.lookup, earlier.floor),
        (ReceiptLookup::Missing, Some(floor))
    );
    // A third GPU floors from it too, at most the ceiling of three.
    let three = launch(&[FIRST, SECOND, THIRD], &[FIRST, SECOND, THIRD]);
    assert_eq!(three.earlier(&state).floor, Some(floor));
    let one_more = launch(&[FIRST, SECOND, THIRD], &[FIRST, SECOND]);
    assert_eq!(one_more.earlier(&state).floor, Some(floor));

    // At most the split's static ceiling across both.
    let (_root, state) = temp_state();
    before.measure(&state, 1_000_000);
    assert_eq!(
        pair.earlier(&state).floor,
        Some(SubsetFloor {
            tokens: 933_888,
            ..floor
        })
    );
    // Never at or below the fallback.
    let (_root, state) = temp_state();
    before.measure(&state, 184_320);
    assert_eq!(pair.earlier(&state).floor, None);
    assert_eq!(pair.launch(&state).limit, 262_144);
    // A pin stands.
    let (_root, state) = temp_state();
    before.measure(&state, 327_680);
    let pinned = launch_on(
        &host_on(&[FIRST, SECOND], DRIVER),
        &[FIRST, SECOND],
        &[FIRST, SECOND],
        Some(100_000),
    );
    assert_eq!(pinned.earlier(&state).floor, None);
    assert_eq!(pinned.launch(&state).limit, 100_000);
    // A subset whose preset this build writes differently.
    let (_root, state) = temp_state();
    let mut receipt = before.receipt(327_680);
    receipt.profile.backend_revision = receipt
        .profile
        .backend_revision
        .split(' ')
        .map(|word| {
            if word.starts_with("preset:") {
                "preset:00000000"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    write_report(&state, &report(&receipt, &before.facts)).unwrap();
    write_receipt(&state, &receipt).unwrap();
    assert_eq!(pair.earlier(&state).floor, None);
    assert_eq!(pair.launch(&state).limit, 262_144);
}

/// A receipt's set token names its GPUs only by digest, so they are found
/// among the GPUs its host lists; the CUDA order puts qualified models
/// first.
#[test]
fn a_set_token_names_gpus_among_those_listed() {
    let three = launch(&[FIRST, SECOND, THIRD], &[SECOND, THIRD]);
    let (_, token) = split_gpu_token(&three.target.profile.backend_revision);
    assert_eq!(
        token_gpus(token.unwrap(), &three.facts),
        Some(vec![SECOND.to_owned(), THIRD.to_owned()])
    );
    let all = launch(&[FIRST, SECOND, THIRD], &[FIRST, SECOND, THIRD]);
    let (_, token) = split_gpu_token(&all.target.profile.backend_revision);
    assert_eq!(
        token_gpus(token.unwrap(), &three.facts).map(|used| used.len()),
        Some(3)
    );
    assert_eq!(token_gpus("gpus:2-00000000", &three.facts), None);
    assert_eq!(token_gpus("gpus:4-00000000", &three.facts), None);
    assert_eq!(token_gpus("gpus:x", &three.facts), None);
    // Recorded without its GPUs, a receipt with a token finds them.
    let (_root, state) = temp_state();
    three.record_replaced(&state, &three.receipt(500_000), &three);
    assert_eq!(entries(&state)[0].used_gpus, [SECOND, THIRD]);
}

/// A restore replaces an earlier restore's suffix, and a long method is cut
/// so the receipt still fits.
#[test]
fn a_restored_method_carries_one_suffix_and_fits_a_receipt() {
    let suffix = " (restored from the measurement of 2026-12-09)";
    assert_eq!(method_with("probe", suffix), format!("probe{suffix}"));
    assert_eq!(
        method_with(
            "probe (carried over from the measurement of 2026-12-08; the host now lists more \
             GPUs)",
            suffix
        ),
        format!("probe{suffix}")
    );
    let long = "é".repeat(600);
    let method = method_with(&long, suffix);
    assert!(
        method.len() <= super::super::MAX_FIELD_BYTES,
        "{}",
        method.len()
    );
    assert!(method.ends_with(suffix));
}

#[test]
fn linux_layout_never_carries_or_floors_a_different_worker() {
    let before = launch(&[FIRST], &[FIRST]);
    let (_root, state) = temp_state();
    before.measure(&state, 327_680);
    let mut added = launch(&[FIRST, SECOND], &[FIRST]);
    let mut pair = launch(&[FIRST, SECOND], &[FIRST, SECOND]);
    assert!(added.earlier(&state).carried_over());
    assert!(pair.earlier(&state).floor.is_some());
    for next in [&mut added, &mut pair] {
        let revision = &mut next.target.profile.backend_revision;
        let offset = revision.find(" gpus:").unwrap_or(revision.len());
        revision.insert_str(offset, " plan:12345678");
        let earlier = next.earlier(&state);
        assert_eq!((earlier.restored(), earlier.floor), (None, None));
        assert!(!earlier.carried_over());
    }
}

/// A launch resolves its measurement, starts the worker without the lock,
/// then tries to restore it. Make the competing write during that gap.
fn assert_preserved(state: &Path, launch: &Launch, earlier: &Earlier) {
    let saved = || {
        (
            std::fs::read(receipt_path(state, &launch.target.profile)).unwrap(),
            std::fs::read(file(state)).unwrap(),
        )
    };
    let expected = saved();
    apply(state, &launch.target, &launch.facts, earlier);
    let current = saved();
    assert!(current.0 == expected.0, "overwrote the receipt");
    assert!(current.1 == expected.1, "changed validation history");
}

#[test]
fn restore_guard_preserves_a_measurement_that_arrived_during_launch() {
    let pair = launch(&[FIRST, SECOND], &[FIRST, SECOND]);
    for tokens in [765_952, 700_000] {
        let (_root, state) = temp_state();
        pair.record(&state, &pair.receipt(765_952));
        let earlier = pair.earlier(&state);
        assert!(earlier.restored().is_some());
        assert_eq!(pair.target.lookup(&state), ReceiptLookup::Missing);
        let mut newer = pair.receipt(tokens);
        newer.measured_at_ms += 1;
        write_receipt(&state, &newer).unwrap();
        assert_preserved(&state, &pair, &earlier);
    }
}

#[test]
fn restore_guard_distinguishes_stale_receipts_even_without_reports() {
    let (_root, state) = temp_state();
    let pair = launch(&[FIRST, SECOND], &[FIRST, SECOND]);
    let first = launch(&[FIRST, SECOND], &[FIRST]);
    pair.record(&state, &pair.receipt(765_952));
    let mut stale = first.receipt(184_320);
    write_receipt(&state, &stale).unwrap();
    let earlier = pair.earlier(&state);
    assert!(earlier.restored().is_some());
    assert!(earlier.keep.is_none());
    stale.method.push_str(" updated");
    write_receipt(&state, &stale).unwrap();
    assert_eq!(earlier.lookup, pair.earlier(&state).lookup);
    assert_preserved(&state, &pair, &earlier);
}

#[test]
fn restore_guard_rechecks_history_before_recording_even_the_replaced_receipt() {
    let pair = launch(&[FIRST, SECOND], &[FIRST, SECOND]);
    let first = launch(&[FIRST, SECOND], &[FIRST]);
    for tokens in [765_952, 700_000] {
        let (_root, state) = temp_state();
        first.measure(&state, 184_320);
        pair.record(&state, &pair.receipt(765_952));
        let earlier = pair.earlier(&state);
        assert!(earlier.keep.is_some());
        // A newer entry can yield exactly the same restored receipt when
        // the method suffix is normalized. Its source still changed.
        let mut replacement = pair.receipt(tokens);
        replacement
            .method
            .push_str(" (restored from the measurement of 2026-12-08)");
        pair.record(&state, &replacement);
        if tokens == 765_952 {
            assert_eq!(earlier.lookup, pair.earlier(&state).lookup);
        }
        assert_preserved(&state, &pair, &earlier);
    }
}

#[test]
fn restore_guard_excludes_history_writes_and_releases_after_contention() {
    let (_root, state) = temp_state();
    let pair = launch(&[FIRST, SECOND], &[FIRST, SECOND]);
    let first = launch(&[FIRST, SECOND], &[FIRST]);
    let replaced = first.measure(&state, 184_320);
    pair.record(&state, &pair.receipt(765_952));
    let earlier = pair.earlier(&state);
    let lock = ReceiptGuard::acquire(&state).unwrap();
    assert_preserved(&state, &pair, &earlier);
    let error = record_validation(
        &state,
        &pair.facts,
        &pair.receipt(700_000),
        &pair.facts,
        None,
        true,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    drop(lock);
    apply(&state, &pair.target, &pair.facts, &earlier);
    assert_eq!(pair.target.lookup(&state), earlier.lookup);
    let history = entries(&state);
    assert_eq!(history[0].receipt(), *earlier.restored().unwrap());
    assert_eq!(history[1].receipt(), replaced);
}

#[test]
fn restore_guard_checks_floor_sources_even_when_the_ceiling_hides_the_change() {
    let (_root, state) = temp_state();
    let before = launch(&[FIRST], &[FIRST]);
    let pair = launch(&[FIRST, SECOND], &[FIRST, SECOND]);
    let record = |tokens| {
        record_validation(
            &state,
            &pair.facts,
            &before.receipt(tokens),
            &before.facts,
            None,
            true,
        )
        .unwrap();
    };
    record(1_000_000);
    let earlier = pair.earlier(&state);
    assert_eq!(earlier.floor.unwrap().tokens, 933_888);
    record(990_000);
    let current = pair.earlier(&state);
    assert_eq!(earlier.floor, current.floor);
    let guard = ReceiptGuard::acquire(&state).unwrap();
    guard
        .check_earlier(&pair.target, &pair.facts, &current)
        .unwrap();
    let error = guard
        .check_earlier(&pair.target, &pair.facts, &earlier)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
}

#[test]
fn restore_guard_leaves_history_alone_if_the_stale_floor_was_replaced() {
    let (_root, state) = temp_state();
    let before = launch(&[FIRST], &[FIRST]);
    let pair = launch(&[FIRST, SECOND], &[FIRST, SECOND]);
    before.measure(&state, 327_680);
    let earlier = pair.earlier(&state);
    assert!(earlier.keep.is_some() && earlier.restored().is_none());
    let current = pair.measure(&state, 765_952);
    apply(&state, &pair.target, &pair.facts, &earlier);
    assert_eq!(pair.target.lookup(&state), ReceiptLookup::Matched(current));
    assert!(!file(&state).exists());
}

#[test]
fn restore_guard_checks_matched_receipts_for_a_caller_holding_the_lock() {
    let (_root, state) = temp_state();
    let pair = launch(&[FIRST, SECOND], &[FIRST, SECOND]);
    let mut receipt = pair.measure(&state, 765_952);
    let earlier = pair.earlier(&state);
    receipt.method.push_str(" updated");
    write_receipt(&state, &receipt).unwrap();
    let guard = ReceiptGuard::acquire(&state).unwrap();
    let error = guard
        .apply_earlier(&pair.target, &pair.facts, &earlier)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(pair.target.lookup(&state), ReceiptLookup::Matched(receipt));
}

#[test]
fn a_launch_without_anything_to_record_never_creates_the_inventory() {
    let (_root, state) = temp_state();
    let first = launch(&[FIRST], &[FIRST]);
    first.launch(&state);
    first.record(&state, &first.receipt(184_320));
    assert!(!state.join(RECEIPT_DIRECTORY).exists());
}

#[test]
fn a_subset_floor_requires_the_same_pinned_weights_tier_and_revision() {
    // Synthetic receipts test the keys and layout. These are not GPU measurements.
    let q4 =
        |devices: &[&str]| launch_tier(&host_on(devices, DRIVER), devices, devices, None, "Q4_K_M");
    let single = q4(&[FIRST]);
    let mut pair = q4(&[FIRST, SECOND]);
    let (_root, state) = temp_state();
    single.measure(&state, 327_680);
    assert_eq!(pair.earlier(&state).floor.unwrap().tokens, 327_680);
    let default_pair = launch(&[FIRST, SECOND], &[FIRST, SECOND]);
    assert!(default_pair.earlier(&state).floor.is_none());
    let set = pair.target.gpus.known().unwrap();
    assert!(pair.target.llama_set(set).is_some());
    pair.target.profile.weights = "other@revision:Q4_K_M".into();
    assert!(pair.target.llama_set(set).is_none());
    let (_other, state) = temp_state();
    launch(&[FIRST], &[FIRST]).measure(&state, 327_680);
    assert!(q4(&[FIRST, SECOND]).earlier(&state).floor.is_none());
}

mod plans;

#[test]
fn schema_one_keeps_its_original_limits_and_upgrades_on_write() {
    let (_root, state) = temp_state();
    let listed = [FIRST, SECOND];
    let make = |n| {
        let l = launch_on(
            &host_on(&listed, &format!("driver-{n}")),
            &listed,
            &listed,
            None,
        );
        Validation::new(
            &l.receipt(196_608),
            &l.facts,
            vec![FIRST.into(), SECOND.into()],
        )
    };
    let old: Vec<_> = (0..OLD_ENTRIES).map(make).collect();
    let mut value = serde_json::json!({"schema_version":1,"entries":old});
    let mut previous = serde_json::to_vec(&value).unwrap();
    assert!(previous.len() < OLD_BYTES);
    previous.resize(OLD_BYTES, b' ');
    let pair = launch(&listed, &listed);
    pair.record(&state, &pair.receipt(196_608));
    let path = file(&state);
    std::fs::write(&path, &previous).unwrap();
    assert_eq!(entries(&state), old);
    assert_eq!(std::fs::read(&path).unwrap(), previous);
    pair.record(&state, &pair.receipt(262_144));
    assert_eq!(entries(&state)[1..], old);
    let current: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(current["schema_version"], 2);
    let refused = |bytes: &[u8]| decode_history(bytes, "llama.cpp", "qwen4-abliterated").is_err();
    previous.push(b' ');
    assert!(refused(&previous));
    value["entries"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!(make(9)));
    assert!(refused(&serde_json::to_vec(&value).unwrap()));
    assert!(refused(
        br#"{"schema_version":1,"entries":[],"other":true}"#
    ));
    assert!(refused(
        br#"{"schema_version":2,"entries":[],"entries":[]}"#
    ));
}

#[test]
fn conflicting_versions_and_unreadable_private_files_survive_writes() {
    use std::os::unix::fs::PermissionsExt;
    let (_root, state) = temp_state();
    let pair = launch(&[FIRST, SECOND], &[FIRST, SECOND]);
    let receipt = pair.receipt(196_608);
    pair.record(&state, &receipt);
    let path = file(&state);
    for bytes in [
        r#"{"schema_version":3,"schema_version":2,"entries":[]}"#,
        r#"{"schema_version":2,"schema_version":3,"entries":[]}"#,
        r#"{"schema_version":"future","entries":[]}"#,
    ] {
        std::fs::write(&path, bytes).unwrap();
        assert!(matches!(
            read_validations(&state, "llama.cpp", "qwen4-abliterated"),
            Stored::Ambiguous
        ));
        pair.record(&state, &receipt);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let before = std::fs::read(&path).unwrap();
    assert!(record_validation(&state, &pair.facts, &receipt, &pair.facts, None, true).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
}
