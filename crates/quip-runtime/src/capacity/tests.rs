use super::*;
use std::{
    num::NonZeroU32,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
};

pub(super) fn profile() -> CapacityProfile {
    CapacityProfile {
        host: host_fingerprint(),
        backend: "omlx".into(),
        backend_revision: "0.8.5 0123456789abcdef preset:01234567".into(),
        model: "qwen4-abliterated".into(),
        weights: "fixture/qwen4@0123".into(),
        instances: 1,
        ple_ssd_offload: false,
    }
}

pub(super) fn state() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let state = root.path().join("state with spaces");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&state)
        .unwrap();
    (root, state)
}

/// A managed oMLX target with an optional context and instance pin on a
/// host that fits `maximum` instances.
pub(super) fn omlx_target(
    context: Option<u32>,
    instances: Option<u32>,
    maximum: u32,
) -> CapacityTarget {
    let mut managed = ManagedOmlxSettings::new("/fixture/python".into());
    managed.context_tokens = context;
    managed.instances = instances.and_then(NonZeroU32::new);
    CapacityTarget::omlx_with_maximum(&managed, maximum, &HostFacts::detect()).unwrap()
}

fn llama_target(context: Option<u32>) -> CapacityTarget {
    llama_target_with_offload(context, false)
}

fn llama_target_with_offload(context: Option<u32>, allow_partial_offload: bool) -> CapacityTarget {
    use host::gpu::tests::FIRST;

    let managed = ManagedLlamaSettings {
        context_tokens: context,
        ..ManagedLlamaSettings::default()
    };
    let host = validations::tests::host_on(&[FIRST], "595.91.07");
    let gpus = GpuFacts::Known(GpuSetFacts {
        limits: None,
        listed: 1,
        legacy: Some(FIRST.into()),
        used: vec![FIRST.into()],
        memory_total_mib: vec![Some(24_564)],
    });
    CapacityTarget::llama(&managed, setup_tier(), &host, allow_partial_offload, &gpus).unwrap()
}

#[test]
fn full_context_binds_the_legacy_gpu_even_if_the_normal_profile_omits_it() {
    use host::gpu::tests::{FIRST, SECOND};
    let mut trial_profiles = Vec::new();
    for id in [FIRST, SECOND] {
        let host = validations::tests::host_on(&[id], "595.91.07");
        let gpus = GpuFacts::Known(GpuSetFacts {
            limits: None,
            listed: 1,
            legacy: Some(id.into()),
            used: vec![id.into()],
            memory_total_mib: vec![Some(24_564)],
        });
        let target = CapacityTarget::llama(
            &ManagedLlamaSettings::default(),
            setup_tier(),
            &host,
            false,
            &gpus,
        )
        .unwrap();
        assert!(target.gpus.token().is_none());
        let profile = target.full_context_profile();
        assert!(profile.backend_revision.contains(" fit:"));
        assert!(profile.backend_revision.contains(" gpus:1-"));
        trial_profiles.push(profile);
    }
    assert_ne!(trial_profiles[0], trial_profiles[1]);
}

#[test]
fn one_gpu_q8_is_separate_from_f16_and_bound_to_the_pin() {
    use elastic::KvCache;
    use host::gpu::tests::{FIRST, SECOND};
    let mut target = llama_target(None);
    let host = validations::tests::host_on(&[FIRST, SECOND], "595.91.07");
    let on = |gpus| {
        CapacityTarget::llama(
            &ManagedLlamaSettings::default(),
            setup_tier(),
            &host,
            false,
            &gpus,
        )
        .unwrap()
    };
    assert_eq!(on(GpuFacts::Unknown).full_context_cache(), KvCache::F16);
    let selected = on(GpuFacts::Known(GpuSetFacts {
        limits: None,
        listed: 2,
        legacy: Some(FIRST.into()),
        used: vec![FIRST.into()],
        memory_total_mib: vec![Some(24_564)],
    }));
    assert_eq!(selected.full_context_cache(), KvCache::Q8);
    assert_eq!(
        selected.full_context_profile().backend_revision,
        target.full_context_profile().backend_revision
    );
    assert_ne!(
        selected.profile.backend_revision,
        target.profile.backend_revision
    );
    let split = on(GpuFacts::Known(GpuSetFacts {
        limits: None,
        listed: 2,
        legacy: Some(FIRST.into()),
        used: vec![FIRST.into(), SECOND.into()],
        memory_total_mib: vec![Some(24_564), Some(24_564)],
    }));
    assert_eq!(split.full_context_cache(), KvCache::F16);
    assert!(
        split
            .full_context_profile()
            .backend_revision
            .contains(" fit:83097ed8 ")
    );
    let ordinary = target.profile.clone();
    let profile = target.full_context_profile();
    assert_eq!(target.profile, ordinary);
    assert_eq!(target.full_context_cache(), KvCache::Q8);
    assert!(profile.backend_revision.contains(" fit:31298933 "));
    for previous in ["fit:c64c7129", "fit:5310081f", "fit:83097ed8"] {
        let mut old = profile.clone();
        old.backend_revision = old.backend_revision.replace("fit:31298933", previous);
        assert_ne!(old.digest(), profile.digest());
    }
    let managed = ManagedLlamaSettings {
        model: "qwen4-standard".into(),
        ..ManagedLlamaSettings::default()
    };
    let entry = quip_models::catalog::catalog_entry(&managed.model).unwrap();
    let control = CapacityTarget::llama(
        &managed,
        GgufTier::setup(entry),
        &validations::tests::host_on(&[FIRST], "595.91.07"),
        false,
        &target.gpus,
    )
    .unwrap();
    assert_eq!(control.full_context_cache(), KvCache::Q8);
    assert!(
        control
            .full_context_profile()
            .backend_revision
            .contains(" fit:5310081f ")
    );
    target.profile.weights.push('x');
    assert_eq!(target.full_context_cache(), KvCache::F16);
    assert!(
        target
            .full_context_profile()
            .backend_revision
            .contains(" fit:83097ed8 ")
    );
    target.profile = ordinary;
    target.profile.backend_revision.push('x');
    assert_eq!(target.full_context_cache(), KvCache::F16);
}

#[test]
fn full_window_keeps_the_f16_host_floor() {
    use super::probe::measure::{check_full_window_memory, full_window_host_bytes};
    let context = quip_types::FULL_CONTEXT_TOKENS;
    let overhead = plan::QWEN4_B13085_OVERHEAD.bytes(context);
    for (split, required) in [(false, 69_337_022_067_u64), (true, 70_215_083_571)] {
        let bytes =
            full_window_host_bytes(29_715_747_104 + 899_283_168, overhead, split, false).unwrap();
        assert_eq!(required, bytes);
        assert!(check_full_window_memory(bytes, Some(required.div_ceil(1024))).is_ok());
        assert!(check_full_window_memory(bytes, Some(required.div_ceil(1024) - 1)).is_err());
        assert!(check_full_window_memory(bytes, Some(64 * 1024 * 1024)).is_err());
        assert!(check_full_window_memory(bytes, None).is_err());
    }
    let trial =
        full_window_host_bytes(29_715_747_712 + 899_283_680, overhead, false, true).unwrap();
    assert_eq!(trial, 71_680 * plan::MIB);
    assert!(check_full_window_memory(trial, Some(trial / 1024)).is_ok());
    assert!(check_full_window_memory(trial, Some(trial / 1024 - 1)).is_err());
    let big = 80 * plan::GIB;
    assert_eq!(
        full_window_host_bytes(big, overhead, false, true),
        full_window_host_bytes(big, overhead, false, false)
    );
    assert!(full_window_host_bytes(u64::MAX, 1, false, true).is_err());
}

/// The tier setup installs for the default Linux model.
fn setup_tier() -> GgufTier {
    GgufTier::setup(
        quip_models::catalog::catalog_entry(&ManagedLlamaSettings::default().model).unwrap(),
    )
}

fn matched(target: &CapacityTarget, tokens: u64) -> ReceiptLookup {
    ReceiptLookup::Matched(CapacityReceipt::new(
        target.profile.clone(),
        tokens,
        MEASURED_AT,
        "probe",
    ))
}

// 2026-12-09T00:00:00Z
const MEASURED_AT: TimestampMs = 1_796_774_400_000;

#[test]
fn written_receipts_are_private_and_read_back_for_the_same_profile() {
    let (_root, state) = state();
    assert_eq!(read_receipt(&state, &profile()), ReceiptLookup::Missing);
    let receipt = CapacityReceipt::new(profile(), 262_144, MEASURED_AT, "fixture probe");
    let path = write_receipt(&state, &receipt).unwrap();
    assert_eq!(
        path,
        state.join("capacity").join("omlx-qwen4-abliterated.json")
    );
    use std::os::unix::fs::MetadataExt;
    assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    assert_eq!(
        std::fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
        0o700
    );
    assert_eq!(
        read_receipt(&state, &profile()),
        ReceiptLookup::Matched(receipt.clone())
    );
    let replacement = CapacityReceipt::new(profile(), 131_072, MEASURED_AT + 1, "rerun");
    write_receipt(&state, &replacement).unwrap();
    assert_eq!(
        read_receipt(&state, &profile()),
        ReceiptLookup::Matched(replacement)
    );
}

#[test]
fn receipt_guard_excludes_other_writers_only_in_its_own_state() {
    let (_root, state_dir) = state();
    let (_other, other) = state();
    let candidate = CapacityReceipt::new(profile(), 524_288, MEASURED_AT, "probe");
    let guard = ReceiptGuard::acquire(&state_dir).unwrap();
    let path = guard.write_receipt(&candidate).unwrap();
    assert_eq!(
        path,
        receipt_path(&state_dir.canonicalize().unwrap(), &candidate.profile)
    );
    for error in [
        write_receipt(&state_dir, &candidate).unwrap_err(),
        restore_receipt(&state_dir, &candidate.profile, None).unwrap_err(),
        rollback_probe_receipt(&state_dir, &candidate, None).unwrap_err(),
    ] {
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    }
    write_receipt(&other, &candidate).unwrap();
    drop(guard);
    assert!(rollback_probe_receipt(&state_dir, &candidate, None).unwrap());
    assert!(!path.exists());
    assert_eq!(
        current_receipt(&other, &candidate.profile).as_ref(),
        Some(&candidate)
    );
}

#[test]
fn rollback_is_idempotent_and_preserves_removed_or_unrecognized_receipts() {
    let (_root, state) = state();
    let candidate = CapacityReceipt::new(profile(), 524_288, MEASURED_AT, "probe");
    let mut previous = candidate.clone();
    previous.profile.weights.push_str("-old");
    previous.context_tokens = 4_096;
    let rollback = || rollback_probe_receipt(&state, &candidate, Some(&previous)).unwrap();

    let path = write_receipt(&state, &candidate).unwrap();
    assert!(rollback());
    assert!(rollback());
    assert_eq!(
        current_receipt(&state, &candidate.profile).as_ref(),
        Some(&previous)
    );
    std::fs::remove_file(&path).unwrap();
    assert!(!rollback());
    assert!(!path.exists());
    let dir = Directory::create(path.parent().unwrap()).unwrap();
    let other = br#"{"schema_version":999}"#;
    dir.write(&receipt_name(&candidate.profile), other, || Ok(()))
        .unwrap();
    assert!(!rollback());
    assert_eq!(std::fs::read(path).unwrap(), other);
}

#[test]
fn a_probe_restores_the_receipt_it_replaced_or_removes_its_own() {
    let (_root, state) = state();
    assert_eq!(current_receipt(&state, &profile()), None);
    // With no previous receipt, restoring removes the probe's.
    let probed = CapacityReceipt::new(profile(), 589_824, MEASURED_AT, "probe");
    write_receipt(&state, &probed).unwrap();
    restore_receipt(&state, &profile(), None).unwrap();
    assert_eq!(read_receipt(&state, &profile()), ReceiptLookup::Missing);
    restore_receipt(&state, &profile(), None).unwrap();

    // A stale previous receipt is still the one a probe replaced, and comes
    // back exactly, as does one below the minimum that `write_receipt`
    // refuses.
    let stale = CapacityReceipt::new(
        CapacityProfile {
            weights: "fixture/qwen4@old".into(),
            ..profile()
        },
        262_144,
        MEASURED_AT,
        "older probe",
    );
    write_receipt(&state, &stale).unwrap();
    assert_eq!(current_receipt(&state, &profile()), Some(stale.clone()));
    write_receipt(&state, &probed).unwrap();
    restore_receipt(&state, &profile(), Some(&stale)).unwrap();
    assert_eq!(current_receipt(&state, &profile()), Some(stale));
    let small = CapacityReceipt::new(profile(), 4_096, MEASURED_AT, "tiny");
    restore_receipt(&state, &profile(), Some(&small)).unwrap();
    assert_eq!(current_receipt(&state, &profile()), Some(small));

    // A receipt for another backend or model is never written in its place.
    let other = CapacityReceipt::new(
        CapacityProfile {
            model: "another-model".into(),
            ..profile()
        },
        262_144,
        MEASURED_AT,
        "other",
    );
    assert_eq!(
        restore_receipt(&state, &profile(), Some(&other))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    std::fs::write(receipt_path(&state, &profile()), b"{").unwrap();
    assert_eq!(current_receipt(&state, &profile()), None);
}

#[test]
fn receipts_for_another_host_or_profile_are_ignored_and_name_the_field() {
    let (_root, state) = state();
    for (changed, field) in [
        (
            CapacityProfile {
                host: fingerprint(&[HostFact::new("os", "other")]),
                ..profile()
            },
            "host",
        ),
        (
            CapacityProfile {
                backend_revision: "0.9.0 fedcba9876543210 preset:01234567".into(),
                ..profile()
            },
            "backend revision",
        ),
        (
            CapacityProfile {
                weights: "fixture/qwen4@4567".into(),
                ..profile()
            },
            "weights",
        ),
        (
            CapacityProfile {
                instances: 2,
                ..profile()
            },
            "instances",
        ),
        (
            CapacityProfile {
                ple_ssd_offload: true,
                ..profile()
            },
            "PLE SSD offload",
        ),
    ] {
        write_receipt(
            &state,
            &CapacityReceipt::new(changed, 65_536, MEASURED_AT, "probe"),
        )
        .unwrap();
        let lookup = read_receipt(&state, &profile());
        assert!(matches!(lookup, ReceiptLookup::Stale { .. }), "{lookup:?}");
        let capacity = ContextCapacity::resolve(1_048_576, Some(1_048_576), lookup);
        assert_eq!(capacity.limit, 1_048_576);
        assert_eq!(
            capacity.reason(),
            format!(
                "configured backend limit; the saved measurement is for another host or profile \
                 ({field} changed)"
            )
        );
    }
}

#[test]
fn malformed_receipts_are_reported_without_failing() {
    let (_root, state) = state();
    let directory = Directory::create(&state.join("capacity")).unwrap();
    for bytes in [
        b"not json".as_slice(),
        br#"{"schema_version":99}"#.as_slice(),
    ] {
        directory
            .write("omlx-qwen4-abliterated.json", bytes, || Ok(()))
            .unwrap();
        assert!(matches!(
            read_receipt(&state, &profile()),
            ReceiptLookup::Invalid(_)
        ));
    }
    let mut receipt = CapacityReceipt::new(profile(), 1, MEASURED_AT, "probe");
    assert!(write_receipt(&state, &receipt).is_err());
    receipt.context_tokens = 65_536;
    receipt.method = "line\nbreak".into();
    assert!(write_receipt(&state, &receipt).is_err());
}

#[test]
fn the_effective_limit_is_the_smallest_known_limit_and_says_why() {
    let configured = ContextCapacity::configured(1_048_576);
    assert_eq!(configured.limit, 1_048_576);
    assert_eq!(
        configured.reason(),
        "configured backend limit; not measured on this host"
    );
    let receipt = |tokens| {
        ReceiptLookup::Matched(CapacityReceipt::new(
            profile(),
            tokens,
            MEASURED_AT,
            "probe",
        ))
    };
    let measured = ContextCapacity::resolve(1_048_576, Some(1_048_576), receipt(262_144));
    assert_eq!(measured.limit, 262_144);
    assert_eq!(
        measured.reason(),
        "measured on 2026-12-09; configured 1,048,576"
    );
    let backend = ContextCapacity::resolve(65_536, Some(1_048_576), receipt(262_144));
    assert_eq!(backend.limit, 65_536);
    assert_eq!(
        backend.reason(),
        "clamped by the backend launch limit; measured 262,144 on 2026-12-09"
    );
    let model = ContextCapacity::resolve(2_097_152, Some(1_048_576), ReceiptLookup::Missing);
    assert_eq!(model.limit, 1_048_576);
    assert_eq!(
        model.reason(),
        "clamped by the model limit; not measured on this host; configured 2,097,152"
    );
    let invalid =
        ContextCapacity::resolve(1_048_576, None, ReceiptLookup::Invalid("unreadable".into()));
    assert_eq!(invalid.limit, 1_048_576);
    assert!(invalid.reason().contains("unusable"));

    // The advice names what can raise the limit that applies. A managed
    // engine resolves its ceiling at every launch, so no advice asks for a
    // daemon restart.
    let settings = "Raising it requires a larger context_tokens in the backend settings.";
    assert_eq!(configured.raise_hint(), settings);
    assert_eq!(backend.raise_hint(), settings);
    assert_eq!(
        measured.raise_hint(),
        "Raising it requires a new capacity measurement."
    );
    assert_eq!(
        ContextCapacity::resolve(262_144, None, receipt(262_144)).raise_hint(),
        "Raising it requires a larger context_tokens in the backend settings and a new \
         capacity measurement."
    );
    let model_hint = "This is the largest context the model supports.";
    assert_eq!(model.raise_hint(), model_hint);
    // A managed backend's configured limit is its model profile's limit.
    let managed = ContextCapacity::resolve(1_048_576, Some(1_048_576), ReceiptLookup::Missing);
    assert_eq!(managed.raise_hint(), model_hint);
}

#[test]
fn receipts_below_the_minimum_context_fall_back_to_the_configured_limit() {
    let (_root, state) = state();
    let small = CapacityReceipt::new(profile(), 4_096, MEASURED_AT, "interrupted probe");
    assert_eq!(
        write_receipt(&state, &small).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    // A receipt from another writer is still ignored when read.
    Directory::create(&state.join("capacity"))
        .unwrap()
        .write(
            "omlx-qwen4-abliterated.json",
            &serde_json::to_vec(&small).unwrap(),
            || Ok(()),
        )
        .unwrap();
    let lookup = read_receipt(&state, &profile());
    assert_eq!(lookup, ReceiptLookup::BelowMinimum(small));
    let capacity = ContextCapacity::resolve(1_048_576, None, lookup);
    assert_eq!(capacity.limit, 1_048_576);
    assert_eq!(capacity.ignored, Some(IgnoredReceipt::BelowMinimum(4_096)));
    assert_eq!(
        capacity.reason(),
        "configured backend limit; the saved measurement of 4,096 tokens is below the \
         16,384-token minimum"
    );
    let minimum = CapacityReceipt::new(profile(), 16_384, MEASURED_AT, "probe");
    write_receipt(&state, &minimum).unwrap();
    assert_eq!(
        read_receipt(&state, &profile()),
        ReceiptLookup::Matched(minimum)
    );
}

#[test]
fn a_context_pin_caps_a_receipt_and_applies_without_one() {
    let pinned = omlx_target(Some(500_000), Some(1), 1);
    assert!(!pinned.automatic);
    assert_eq!(pinned.configured, 500_000);
    assert_eq!(pinned.fallback, 500_000);

    // A pin above a receipt is clamped to the measurement.
    let below = pinned.resolve_lookup(matched(&pinned, 300_000));
    assert_eq!(below.limit, 300_000);
    assert_eq!(below.reason(), "measured on 2026-12-09; configured 500,000");
    // A pin never raises the ceiling above a measurement, and a measurement
    // never raises it above the pin.
    let above = pinned.resolve_lookup(matched(&pinned, 622_592));
    assert_eq!(above.limit, 500_000);
    assert_eq!(
        above.reason(),
        "clamped by the backend launch limit; measured 622,592 on 2026-12-09"
    );
    // Without a receipt the pin applies, unmeasured.
    let unmeasured = pinned.resolve_lookup(ReceiptLookup::Missing);
    assert_eq!(unmeasured.limit, 500_000);
    assert!(!unmeasured.automatic);
    assert_eq!(
        unmeasured.reason(),
        "configured backend limit; not measured on this host"
    );

    // Pinned llama.cpp contexts behave the same way.
    let llama = llama_target(Some(184_320));
    assert!(!llama.automatic);
    assert_eq!(
        llama.resolve_lookup(matched(&llama, 184_320)).limit,
        184_320
    );
    assert_eq!(
        llama.resolve_lookup(matched(&llama, 131_072)).limit,
        131_072
    );
    assert_eq!(llama.resolve_lookup(ReceiptLookup::Missing).limit, 184_320);
}

/// Only with `allow_partial_offload` may a context pin run past the
/// full-offload measurement; an automatic context still follows the
/// measurement. Every probe measures entirely on the GPU, so the setting
/// leaves the profile alone, and a receipt measured under either setting
/// applies under the other.
#[test]
fn partial_offload_lets_a_pin_exceed_the_full_offload_measurement() {
    let partial = |context| llama_target_with_offload(context, true);
    let pinned = partial(Some(262_144));
    assert!(pinned.allow_partial_offload);
    assert_eq!(pinned.profile, llama_target(Some(262_144)).profile);
    let (_root, state) = state();
    let (full, spilling) = (llama_target(None), partial(None));
    write_receipt(
        &state,
        &CapacityReceipt::new(full.profile.clone(), 184_320, MEASURED_AT, "probe"),
    )
    .unwrap();
    for target in [&full, &spilling] {
        let resolved = target.resolve(&state);
        assert_eq!(resolved.limit, 184_320);
        assert!(resolved.measured.is_some(), "{resolved:?}");
    }
    let spilled = pinned.resolve_lookup(matched(&pinned, 184_320));
    assert_eq!(spilled.limit, 262_144);
    assert_eq!(
        spilled.reason(),
        "context pin with partial offload; measured 184,320 on 2026-12-09 with the model \
         entirely on the GPU"
    );
    // The pin still applies without a measurement, and a measurement above
    // it does not raise it.
    assert_eq!(pinned.resolve_lookup(ReceiptLookup::Missing).limit, 262_144);
    assert_eq!(
        pinned.resolve_lookup(matched(&pinned, 393_216)).limit,
        262_144
    );
    let automatic = partial(None);
    assert_eq!(
        automatic.resolve_lookup(matched(&automatic, 184_320)).limit,
        184_320
    );
    // Without the setting the pin is clamped to the measurement.
    let full = llama_target(Some(262_144));
    assert_eq!(full.resolve_lookup(matched(&full, 184_320)).limit, 184_320);
}

/// A measurement across several GPUs says how many; one on fewer of them
/// than the launch uses is a provisional floor that says so, for an
/// automatic context only and only above the fallback.
#[test]
fn a_measurement_names_the_gpus_it_spans_and_a_floor_says_it_is_provisional() {
    use host::gpu::tests::{FIRST, SECOND};
    let split = |context: Option<u32>| {
        let managed = ManagedLlamaSettings {
            context_tokens: context,
            ..ManagedLlamaSettings::default()
        };
        let set = GpuSetFacts {
            limits: None,
            listed: 2,
            legacy: Some(FIRST.into()),
            used: vec![FIRST.into(), SECOND.into()],
            memory_total_mib: vec![Some(24_564); 2],
        };
        CapacityTarget::llama(
            &managed,
            setup_tier(),
            &HostFacts::detect(),
            true,
            &GpuFacts::Known(set),
        )
        .unwrap()
    };
    let automatic = split(None);
    assert_eq!(automatic.fallback, 262_144);
    let measured = automatic.resolve_lookup(matched(&automatic, 765_952));
    assert_eq!((measured.limit, measured.gpus), (765_952, 2));
    assert_eq!(measured.cause(), "measured on 2026-12-09 across 2 GPUs");
    let pinned = split(Some(1_000_000));
    assert_eq!(
        pinned.resolve_lookup(matched(&pinned, 765_952)).cause(),
        "context pin with partial offload; measured 765,952 on 2026-12-09 across 2 GPUs with \
         the model entirely on the GPUs"
    );
    // One GPU is not named.
    let single = llama_target(None);
    let measured = single.resolve_lookup(matched(&single, 184_320));
    assert_eq!(
        (measured.gpus, measured.cause().as_str()),
        (1, "measured on 2026-12-09")
    );

    let floor = SubsetFloor {
        tokens: 327_680,
        measured_at_ms: MEASURED_AT,
        gpus: 1,
    };
    let floored = automatic.resolve_with_floor(ReceiptLookup::Missing, Some(floor));
    assert_eq!((floored.limit, floored.floor), (327_680, Some(floor)));
    assert!(!floored.conservative());
    assert_eq!(
        floored.reason(),
        "measured on 2026-12-09 on 1 GPU; provisional across 2 GPUs until a probe measures \
         them; configured 1,048,576"
    );
    assert_eq!(
        floored.raise_hint(),
        "Raising it requires a capacity measurement or a context_tokens pin in the backend \
         settings."
    );
    // Without a measurement a floor drops back to the fallback; it never
    // lowers a ceiling, outlasts a measurement or moves a pin.
    let without = floored.without_measurement();
    assert_eq!((without.limit, without.floor), (262_144, None));
    let low = SubsetFloor {
        tokens: 184_320,
        ..floor
    };
    let fallback = automatic.resolve_with_floor(ReceiptLookup::Missing, Some(low));
    assert_eq!((fallback.limit, fallback.floor), (262_144, None));
    let receipt = automatic.resolve_with_floor(matched(&automatic, 765_952), Some(floor));
    assert_eq!((receipt.limit, receipt.floor), (765_952, None));
    let pin = pinned.resolve_with_floor(ReceiptLookup::Missing, Some(floor));
    assert_eq!((pin.limit, pin.floor), (1_000_000, None));
}

#[test]
fn an_automatic_context_follows_a_receipt_and_falls_back_to_the_conservative_limit() {
    let (_root, state) = state();
    let automatic = omlx_target(None, None, 1);
    assert!(automatic.automatic);
    assert_eq!(automatic.configured, 1_048_576);
    assert_eq!(automatic.model_limit, Some(1_048_576));
    // Without a measurement, this host's conservative fallback applies.
    let memory_bytes = HostFacts::detect().mac().and_then(|mac| mac.memory_bytes);
    assert_eq!(
        automatic.fallback,
        plan::conservative_fallback(plan::FallbackHost::Mac { memory_bytes }, 1_048_576)
    );
    let fallback = automatic.resolve(&state);
    assert_eq!(fallback.limit, automatic.fallback);
    assert!(fallback.automatic);
    assert_eq!(fallback.conservative(), fallback.limit < 1_048_576);
    assert_eq!(fallback.instances, 1);
    assert_eq!(
        fallback.reason(),
        "conservative automatic limit; not measured on this host; configured 1,048,576"
    );
    assert_eq!(
        fallback.raise_hint(),
        "Raising it requires a capacity measurement or a context_tokens pin in the backend \
         settings."
    );

    write_receipt(
        &state,
        &CapacityReceipt::new(automatic.profile.clone(), 622_592, MEASURED_AT, "probe"),
    )
    .unwrap();
    let measured = automatic.resolve(&state);
    assert_eq!(measured.limit, 622_592);
    assert!(!measured.conservative());
    assert_eq!(
        measured.reason(),
        "measured on 2026-12-09; configured 1,048,576"
    );

    // Without a measurement, a lower fallback can also bound a manual pin.
    let conservative = CapacityTarget {
        fallback: 262_144,
        ..automatic.clone()
    };
    assert_eq!(conservative.resolve(&state).limit, 622_592);
    let unmeasured = conservative.resolve_lookup(ReceiptLookup::Missing);
    assert_eq!(unmeasured.limit, 262_144);
    assert!(unmeasured.conservative());
    assert_eq!(
        unmeasured.reason(),
        "conservative automatic limit; not measured on this host; configured 1,048,576"
    );
    let stale = conservative.resolve_lookup(ReceiptLookup::Stale {
        receipt: CapacityReceipt::new(profile(), 622_592, MEASURED_AT, "probe"),
        changed: ProfileChanges::between(&profile(), &automatic.profile, automatic.instances),
    });
    assert_eq!(stale.limit, 262_144);
    assert!(stale.conservative());
    assert_eq!(stale.without_measurement().limit, 262_144);
    let pinned = CapacityTarget {
        fallback: 262_144,
        automatic: false,
        ..automatic
    };
    let limited = pinned.resolve_lookup(ReceiptLookup::Missing);
    assert_eq!(limited.limit, 262_144);
    assert_eq!(limited.configured, 1_048_576);
    assert!(!limited.conservative());
    assert!(limited.reason().contains("limited by estimated memory"));
    assert_eq!(pinned.resolve(&state).limit, 622_592);

    // Automatic llama.cpp requests the model limit, and without a receipt
    // estimates a window from the installed model and VRAM. Each launch stages
    // the resolved limit, so a receipt can raise it.
    let llama = llama_target(None);
    assert!(llama.automatic);
    assert_eq!((llama.configured, llama.fallback), (1_048_576, 131_072));
    let unmeasured = llama.resolve_lookup(ReceiptLookup::Missing);
    assert_eq!(unmeasured.limit, 131_072);
    assert!(unmeasured.conservative());
    assert_eq!(
        unmeasured.cause(),
        "conservative automatic limit; not measured on this host"
    );
    assert_eq!(
        unmeasured.raise_hint(),
        "Raising it requires a capacity measurement or a context_tokens pin in the backend \
         settings."
    );
    let receipt = llama.resolve_lookup(matched(&llama, 184_320));
    assert_eq!(receipt.limit, 184_320);
    assert!(!receipt.conservative());
    assert_eq!(receipt.cause(), "measured on 2026-12-09");
    assert_eq!(
        receipt.raise_hint(),
        "Raising it requires a new capacity measurement."
    );
    // A pinned llama.cpp context is its own fallback.
    let pinned = llama_target(Some(65_536));
    assert_eq!((pinned.configured, pinned.fallback), (65_536, 65_536));
}

#[test]
fn an_external_endpoint_keeps_its_configured_limit_and_slot_count() {
    let external = ExternalQwenSettings {
        context_tokens: 200_000,
        inference_slots: 2,
        ..ExternalQwenSettings::default()
    };
    let target = CapacityTarget::external(&external, &HostFacts::detect());
    assert!(!target.automatic);
    assert_eq!((target.configured, target.fallback), (200_000, 200_000));
    assert_eq!(target.model_limit, None);
    assert_eq!(target.instances, InstancePolicy::Pinned(2));
    assert_eq!(target.profile.instances, 2);
    assert_eq!(target.resolve_lookup(ReceiptLookup::Missing).limit, 200_000);
    assert_eq!(
        target.resolve_lookup(matched(&target, 65_536)).limit,
        65_536
    );
    let other_slots = CapacityProfile {
        instances: 1,
        ..target.profile.clone()
    };
    assert_eq!(
        ProfileChanges::between(&other_slots, &target.profile, target.instances).to_string(),
        "instances"
    );
}

#[test]
fn an_automatic_instance_match_adopts_the_receipts_count_and_a_pin_requires_equality() {
    let (_root, state) = state();
    // Keep this exact-receipt comparison independent of the test Mac's memory.
    let mut automatic = omlx_target(None, None, 2);
    automatic.profile.instances = 1;
    assert_eq!(automatic.instances, InstancePolicy::Automatic { max: 2 });
    assert_eq!(automatic.profile.instances, 1);
    let measured_with = |count| {
        CapacityReceipt::new(
            CapacityProfile {
                instances: count,
                ..automatic.profile.clone()
            },
            524_288,
            MEASURED_AT,
            "probe",
        )
    };

    write_receipt(&state, &measured_with(2)).unwrap();
    let lookup = automatic.lookup(&state);
    assert_eq!(lookup, ReceiptLookup::Matched(measured_with(2)));
    let capacity = automatic.resolve_lookup(lookup);
    assert_eq!((capacity.limit, capacity.instances), (524_288, 2));
    // The exact lookup still requires the profile's own count.
    assert!(matches!(
        read_receipt(&state, &automatic.profile),
        ReceiptLookup::Stale { .. }
    ));

    // A count above this host's maximum does not match, and zero is malformed.
    write_receipt(&state, &measured_with(3)).unwrap();
    let ReceiptLookup::Stale { changed, .. } = automatic.lookup(&state) else {
        panic!("a count above the maximum should be stale")
    };
    assert_eq!(changed.to_string(), "instances");
    assert_eq!(automatic.resolve(&state).instances, 1);
    assert!(write_receipt(&state, &measured_with(0)).is_err());

    // A pinned count matches only a receipt measured with that count.
    let pinned = omlx_target(None, Some(1), 2);
    assert_eq!(pinned.instances, InstancePolicy::Pinned(1));
    write_receipt(&state, &measured_with(2)).unwrap();
    let ReceiptLookup::Stale { changed, .. } = pinned.lookup(&state) else {
        panic!("a pinned count must match exactly")
    };
    assert!(changed.contains(ProfileField::Instances));
    assert_eq!(pinned.resolve(&state).instances, 1);
    write_receipt(&state, &measured_with(1)).unwrap();
    let capacity = pinned.resolve(&state);
    assert_eq!((capacity.limit, capacity.instances), (524_288, 1));
    let two = omlx_target(None, Some(2), 2);
    assert_eq!(two.profile.instances, 2);
    assert!(matches!(two.lookup(&state), ReceiptLookup::Stale { .. }));
}

/// The `quip-capacity-host-v1` digest, which covered fewer facts.
fn fingerprint_v1(facts: &[&str]) -> String {
    let mut parts = vec!["quip-capacity-host-v1"];
    parts.extend(facts);
    digest(&parts)
}

#[test]
fn a_receipt_from_host_fingerprint_v1_reads_as_stale_with_the_host_named() {
    let (_root, state) = state();
    let target = omlx_target(None, Some(1), 1);
    let v1_facts: Vec<String> = host_facts()
        .iter()
        .filter(|fact| {
            !matches!(
                fact.name.as_str(),
                "macos_major" | "iogpu.wired_limit_mb" | "driver"
            ) && !fact.name.ends_with(".uuid")
        })
        .map(|fact| format!("{}={}", fact.name, fact.value))
        .collect();
    let v1_host = fingerprint_v1(&v1_facts.iter().map(String::as_str).collect::<Vec<_>>());
    assert_ne!(v1_host, host_fingerprint());
    let receipt = CapacityReceipt::new(
        CapacityProfile {
            host: v1_host,
            ..target.profile.clone()
        },
        622_592,
        MEASURED_AT,
        "quip-probe v0",
    );
    write_receipt(&state, &receipt).unwrap();
    let ReceiptLookup::Stale { changed, .. } = target.lookup(&state) else {
        panic!("a v1 receipt must be stale")
    };
    assert_eq!(changed.to_string(), "host");
    let capacity = target.resolve(&state);
    assert_eq!(capacity.limit, target.fallback);
    assert_eq!(
        capacity.cause(),
        "conservative automatic limit; the saved measurement is for another host or profile \
         (host changed)"
    );
    let changes = staleness(&receipt, None, &target);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].label(), "host");

    // A receipt from before preset digests also names the backend revision.
    let old_revision = CapacityReceipt {
        profile: CapacityProfile {
            backend_revision: target
                .profile
                .backend_revision
                .split(" preset:")
                .next()
                .unwrap()
                .into(),
            ..receipt.profile.clone()
        },
        ..receipt
    };
    write_receipt(&state, &old_revision).unwrap();
    let ReceiptLookup::Stale { changed, .. } = target.lookup(&state) else {
        panic!("an old revision must be stale")
    };
    assert_eq!(changed.to_string(), "host and backend revision");
}

#[test]
fn managed_profiles_name_their_presets_and_installed_tier() {
    let host = HostFacts {
        os: "linux".into(),
        arch: "x86_64".into(),
        platform: host::PlatformFacts::Linux(host::LinuxFacts::default()),
    };
    let gpus = GpuFacts::default();
    let omlx = CapacityTarget::omlx_with_maximum(
        &ManagedOmlxSettings::new("/fixture/python".into()),
        1,
        &host,
    )
    .unwrap();
    let revision: Vec<&str> = omlx.profile.backend_revision.split(' ').collect();
    assert_eq!(revision.len(), 3, "{revision:?}");
    assert_eq!(revision[0], crate::engine::omlx::OMLX_VERSION);
    assert_eq!(revision[1].len(), 16);
    assert!(revision[2].starts_with("preset:") && revision[2].len() == "preset:".len() + 8);

    let llama = CapacityTarget::llama(
        &ManagedLlamaSettings::default(),
        setup_tier(),
        &host,
        false,
        &gpus,
    )
    .unwrap();
    let revision: Vec<&str> = llama.profile.backend_revision.split(' ').collect();
    assert_eq!(
        revision[0],
        quip_models::catalog::LLAMA_CPP_CANDIDATE_REVISION
    );
    for (part, prefix) in revision[1..].iter().zip(["bin:", "cuda:", "preset:"]) {
        assert!(part.starts_with(prefix), "{part}");
        assert_eq!(part.len(), prefix.len() + 8, "{part}");
    }
    assert!(llama.profile.weights.ends_with(":Q3_K_M"));
    assert_eq!(llama.instances, InstancePolicy::Automatic { max: 1 });
    // Another tier names its id, and its own file and placement bytes go
    // into the preset digest.
    let setup = setup_tier();
    let other_tier = GgufTier {
        id: "Q4_K_M",
        files: quip_models::catalog::LinuxModelFiles {
            weights: "model-Q4_K_M.gguf",
            weights_bytes: quip_models::catalog::LinuxFileBytes {
                size: 22_905_000_000,
                gpu_resident: 21_684_000_000,
                mtp: 0,
                layer_layout: None,
            },
            ..setup.files
        },
    };
    let changed = |tier| {
        let target =
            CapacityTarget::llama(&ManagedLlamaSettings::default(), tier, &host, false, &gpus)
                .unwrap();
        ProfileChanges::between(&target.profile, &llama.profile, llama.instances).to_string()
    };
    assert_eq!(changed(other_tier), "backend revision and weights tier");
    // A mixed-type recipe that keeps the file name but places other tensors
    // on the host changes only the preset digest.
    let mut mixed = setup;
    mixed.files.weights_bytes.gpu_resident -= 512 << 20;
    assert_eq!(changed(mixed), "backend revision");
    assert_eq!(changed(setup), "");
    // Saved settings name the tier setup installs.
    let settings = Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings::default()),
        ..Settings::default()
    };
    let (_root, config) = state();
    assert_eq!(
        CapacityTarget::for_settings_on(&settings, &host, &gpus).unwrap(),
        llama
    );
    // Without verified weights the installation names the same tier.
    assert_eq!(
        CapacityTarget::for_installation_on(&settings, &config, &host, &gpus).unwrap(),
        llama
    );
}

#[test]
fn profile_changes_list_every_changed_field_in_order() {
    let base = CapacityProfile {
        weights: "repo@1:Q3_K_M".into(),
        ..profile()
    };
    let changed = CapacityProfile {
        host: "sha256:other".into(),
        backend_revision: "other".into(),
        weights: "repo@1:Q4_K_M".into(),
        ..base.clone()
    };
    let changes = ProfileChanges::between(&base, &changed, InstancePolicy::Pinned(1));
    assert_eq!(
        changes.to_string(),
        "host, backend revision and weights tier"
    );
    assert!(ProfileChanges::between(&base, &base, InstancePolicy::Pinned(1)).is_empty());
    assert_ne!(base.digest(), changed.digest());
    assert_eq!(base.digest(), base.clone().digest());
}

#[test]
fn receipt_names_cannot_escape_the_receipt_directory() {
    let profile = CapacityProfile {
        backend: "../external".into(),
        model: "org/model:tag".into(),
        ..profile()
    };
    assert_eq!(receipt_name(&profile), "_._external-org_model_tag.json");
    assert_eq!(
        report_path(Path::new("/state"), &profile.backend, &profile.model),
        Path::new("/state/capacity/report-_._external-org_model_tag.json")
    );
    assert_eq!(utc_date(0), "1970-01-01");
    assert_eq!(utc_date(951_782_400_000), "2000-02-29");
    assert_eq!(grouped(1_048_576), "1,048,576");
    assert_eq!(grouped(999), "999");
}

/// Without a matching receipt the hardware class supplies a conservative
/// default. Explicit pins and external endpoints keep their own values.
#[test]
fn an_unmeasured_automatic_context_launches_at_its_host_class_fallback() {
    use super::host::{MacFacts, PlatformFacts};
    let mac = |gib: Option<u64>| HostFacts {
        os: "macos".into(),
        arch: "aarch64".into(),
        platform: PlatformFacts::Mac(MacFacts {
            model: Some("Mac17,6".into()),
            chip: Some("Apple M5 Max".into()),
            memory_bytes: gib.map(|gib| gib << 30),
            os_version: Some("27.2".into()),
            wired_limit_mb: Some(0),
            translated: false,
        }),
    };
    let automatic = ManagedOmlxSettings::new("/fixture/python".into());
    for (gib, expected) in [
        (Some(512), 262_144),
        (Some(192), 262_144),
        (Some(128), 262_144),
        (Some(127), 262_144),
        (Some(96), 262_144),
        (None, 131_072),
    ] {
        let target = CapacityTarget::omlx_with_maximum(&automatic, 1, &mac(gib)).unwrap();
        assert_eq!(target.fallback, expected, "{gib:?} GiB");
        let capacity = target.resolve_lookup(ReceiptLookup::Missing);
        assert_eq!(capacity.limit, expected, "{gib:?} GiB");
        assert_eq!(
            capacity.cause(),
            "conservative automatic limit; not measured on this host"
        );
        // A matching receipt replaces the fallback, above or below it.
        for measured in [589_824, 98_304] {
            assert_eq!(
                target.resolve_lookup(matched(&target, measured)).limit,
                measured
            );
        }
    }
    // Pins bypass the ordinary 256K default within estimated headroom.
    let mut pinned = automatic.clone();
    pinned.context_tokens = Some(524_288);
    let target = CapacityTarget::omlx_with_maximum(&pinned, 1, &mac(Some(128))).unwrap();
    assert_eq!((target.configured, target.fallback), (524_288, 524_288));
    assert_eq!(target.resolve_lookup(ReceiptLookup::Missing).limit, 524_288);

    pinned.context_tokens = Some(786_432);
    let target = CapacityTarget::omlx_with_maximum(&pinned, 1, &mac(Some(96))).unwrap();
    let fallback = target.resolve_lookup(ReceiptLookup::Missing);
    assert!((262_145..524_288).contains(&fallback.limit));
    assert_eq!(fallback.configured, 786_432);
    assert!(fallback.reason().contains("estimated memory"));
    assert!(fallback.raise_hint().contains("measurement"));
    assert_eq!(
        target.resolve_lookup(matched(&target, 557_056)).limit,
        557_056
    );
    pinned.qwen4_ple_ssd_offload = true;
    let ssd = CapacityTarget::omlx_with_maximum(&pinned, 1, &mac(Some(96))).unwrap();
    assert!(ssd.resolve_lookup(ReceiptLookup::Missing).limit > fallback.limit);

    // Two resident copies need more memory than two SSD-backed copies.
    let mut pair = automatic.clone();
    pair.instances = NonZeroU32::new(2);
    assert_eq!(
        CapacityTarget::omlx_with_maximum(&pair, 2, &mac(Some(128)))
            .unwrap()
            .fallback,
        32_768
    );
    pair.qwen4_ple_ssd_offload = true;
    assert_eq!(
        CapacityTarget::omlx_with_maximum(&pair, 2, &mac(Some(128)))
            .unwrap()
            .fallback,
        131_072
    );
    let llama = llama_target(None);
    assert_eq!(llama.fallback, 131_072);
    assert_eq!(llama.resolve_lookup(ReceiptLookup::Missing).limit, 131_072);
    assert_eq!(llama.resolve_lookup(matched(&llama, 65_536)).limit, 65_536);
    let unknown = CapacityTarget::llama(
        &ManagedLlamaSettings::default(),
        setup_tier(),
        &mac(None),
        false,
        &GpuFacts::Unknown,
    )
    .unwrap();
    assert_eq!(unknown.fallback, 32_768);

    // An external endpoint keeps its configured context.
    let external = ExternalQwenSettings {
        context_tokens: 200_000,
        ..ExternalQwenSettings::default()
    };
    let target = CapacityTarget::external(&external, &mac(Some(128)));
    assert!(!target.automatic);
    assert_eq!(target.fallback, 200_000);
    assert_eq!(target.resolve_lookup(ReceiptLookup::Missing).limit, 200_000);
}

/// With several listed GPUs a launch on just one card needs a token,
/// even if the other card only drives a display.
#[test]
fn only_the_unambiguous_legacy_gpu_omits_the_set_token() {
    use host::{
        EligibilityOptions, GpuChoice, GpuSetFacts, LLAMA_GPU,
        gpu::tests::{FIRST, SECOND, device},
    };
    let rtx_4090 = |uuid| device(uuid, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "595.91.07");
    let gtx_1080 = |uuid| device(uuid, "NVIDIA GeForce GTX 1080", "6.1", 8_192, "595.91.07");
    let revision = |devices: &[host::gpu::GpuDevice], choice: &GpuChoice| {
        let selection =
            LLAMA_GPU.select_all(devices, Some(&[]), EligibilityOptions::default(), choice);
        let host = HostFacts {
            os: "linux".into(),
            arch: "x86_64".into(),
            platform: host::PlatformFacts::Linux(host::LinuxFacts {
                gpus: devices
                    .iter()
                    .map(|gpu| host::linux::KernelGpu {
                        model: gpu.name.clone(),
                        uuid: Some(gpu.uuid.clone()),
                    })
                    .collect(),
                ..Default::default()
            }),
        };
        CapacityTarget::llama(
            &ManagedLlamaSettings::default(),
            setup_tier(),
            &host,
            false,
            &GpuFacts::Known(GpuSetFacts::of(&selection)),
        )
        .unwrap()
        .profile
        .backend_revision
    };
    let plain = llama_target(None).profile.backend_revision;
    assert_eq!(revision(&[rtx_4090(FIRST)], &GpuChoice::All), plain);
    assert_eq!(
        revision(&[gtx_1080(FIRST), rtx_4090(SECOND)], &GpuChoice::All),
        format!("{plain} gpus:1-152447ce")
    );
    let pair = [rtx_4090(SECOND), rtx_4090(FIRST)];
    assert_eq!(
        revision(&pair, &GpuChoice::listed([FIRST])),
        format!("{plain} {}", host::inventory::set_token(&[FIRST.into()]))
    );
    // Both GPUs: the set token, and the preset of the split across them.
    let entry =
        quip_models::catalog::catalog_entry(&ManagedLlamaSettings::default().model).unwrap();
    let devices: Vec<_> = [FIRST, SECOND]
        .into_iter()
        .map(|uuid| plan::split::SplitDevice {
            uuid: uuid.into(),
            memory_total_mib: 24_564,
        })
        .collect();
    let layout =
        crate::engine::llama::GpuLayout::for_tier(entry, setup_tier().files, &devices).unwrap();
    let split = crate::engine::llama::capacity_preset_digest(
        entry.id,
        setup_tier().files,
        &layout,
        Default::default(),
    );
    let (prefix, _) = plain.rsplit_once(" preset:").unwrap();
    assert_eq!(
        revision(&pair, &GpuChoice::All),
        format!("{prefix} preset:{} gpus:2-01d2998b", short_digest(&split))
    );
    assert_ne!(
        revision(&pair, &GpuChoice::All),
        format!("{plain} gpus:2-01d2998b")
    );
    // A split cannot be planned without each GPU's total memory, and
    // neither launches. (Eligibility never uses such a GPU.)
    let unknown_total = GpuSetFacts {
        limits: None,
        listed: 2,
        legacy: Some(FIRST.into()),
        used: vec![FIRST.into(), SECOND.into()],
        memory_total_mib: vec![Some(24_564), None],
    };
    assert!(
        CapacityTarget::llama(
            &ManagedLlamaSettings::default(),
            setup_tier(),
            &HostFacts::detect(),
            false,
            &GpuFacts::Known(unknown_total),
        )
        .is_none()
    );
    assert_eq!(
        revision(&pair, &GpuChoice::listed([SECOND])),
        format!("{plain} gpus:1-152447ce")
    );
    // An unknown set adds nothing until the inventory is read.
    let unknown = CapacityTarget::llama(
        &ManagedLlamaSettings::default(),
        setup_tier(),
        &HostFacts::detect(),
        false,
        &GpuFacts::Unknown,
    )
    .unwrap();
    assert_eq!(unknown.profile.backend_revision, plain);
}

#[test]
fn linux_layout_marks_only_the_plan_when_the_worker_changes() {
    use crate::capacity::elastic::{KvCache, Layout};
    use crate::engine::llama::GpuLayout;
    use host::gpu::tests::{FIRST, SECOND};
    let target = llama_target(None);
    let entry = quip_models::catalog::catalog_entry(&target.profile.model).unwrap();
    let gpu = GpuFacts::Known(GpuSetFacts {
        limits: None,
        listed: 2,
        legacy: Some(FIRST.into()),
        used: vec![SECOND.into()],
        memory_total_mib: vec![Some(24_564)],
    });
    let profile = |worker| CapacityProfile {
        backend_revision: LlamaSet::for_layout(
            entry,
            setup_tier(),
            &gpu,
            &GpuLayout::one(),
            worker,
        )
        .backend_revision,
        ..target.profile.clone()
    };
    let default = profile(plan::LinuxLayout::default());
    let shape = plan::LinuxLayout::new(1, Layout::Shared, KvCache::Q8).unwrap();
    let q8 = profile(shape);
    assert!(plan_token(&default.backend_revision).is_none());
    let token = format!("plan:{}", short_digest(&shape.load_digest()));
    assert_eq!(plan_token(&q8.backend_revision), Some(token.as_str()));
    assert!(q8.backend_revision.contains(&format!(" {token} gpus:")));
    assert_ne!(default.digest(), q8.digest());
    let changes = ProfileChanges::between(&default, &q8, target.instances);
    assert_eq!(changes.fields().collect::<Vec<_>>(), [ProfileField::Plan]);
    let changes = ProfileChanges::between(&target.profile, &q8, target.instances);
    assert!(changes.contains(ProfileField::Plan));
    assert!(changes.contains(ProfileField::Gpus));
    assert!(!changes.contains(ProfileField::BackendRevision));
}
