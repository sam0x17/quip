use super::*;
use quip_runtime::{
    SettingsStore,
    capacity::{
        CapacityReceipt,
        host::{
            EligibilityOptions,
            gpu::{ComputeMode, GpuDetails, GpuDevice},
        },
        write_receipt,
    },
};

const E97: &str = "GPU-e97ced9a-8975-3c69-2ee4-b5506c58b591";
const F3A: &str = "GPU-f3a81c52-1d2e-4f7a-9c11-2e5d6f708192";
const C1D: &str = "GPU-1c2d3e4f-0000-4000-8000-000000000001";
const ABSENT: &str = "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192";

fn device(uuid: &str, name: &str, capability: &str, mib: u64) -> GpuDevice {
    GpuDevice {
        uuid: uuid.into(),
        name: name.into(),
        compute_capability: Some(capability.into()),
        memory_total_mib: Some(mib),
        driver: Some("595.91.07".into()),
    }
}

fn rtx_4090(uuid: &str) -> GpuDevice {
    device(uuid, "NVIDIA GeForce RTX 4090", "8.9", 24_564)
}

fn row(uuid: &str, index: u32) -> GpuDetails {
    GpuDetails {
        uuid: uuid.into(),
        compute_mode: Some(ComputeMode::Default),
        mig_enabled: None,
        display_active: Some(false),
        index: Some(index),
        pci_bus_id: None,
    }
}

fn read(devices: Vec<GpuDevice>, details: Option<Vec<GpuDetails>>) -> DetectedGpus {
    DetectedGpus {
        selection: LLAMA_GPU.select_all(
            &devices,
            details.as_deref(),
            EligibilityOptions::default(),
            &GpuChoice::All,
        ),
        devices,
        details,
        choice: GpuChoice::All,
    }
}

/// Two RTX 4090s: GPU 0 is GPU-e97ced9a…, GPU 1 is GPU-f3a81c52….
fn two() -> HostGpus {
    HostGpus::Read(Ok(read(
        vec![rtx_4090(E97), rtx_4090(F3A)],
        Some(vec![row(E97, 0), row(F3A, 1)]),
    )))
}

fn llama() -> Settings {
    Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(Default::default()),
        ..Settings::default()
    }
}

fn prepared(value: &str, gpus: impl FnOnce() -> HostGpus) -> Result<Prepared, String> {
    prepare(&llama(), Some(value), gpus)
}

#[test]
fn the_memory_reserve_caps_the_engine_without_overwriting_the_saved_limits() {
    let mut settings = llama();
    let ExecutionSettings::ManagedLlamaCpp(managed) = &mut settings.execution else {
        unreachable!()
    };
    managed.os_reserve_percent = 20;
    let prepared = prepare(&settings, Some("0:60%,1:100%"), two).unwrap();
    assert_eq!(
        prepared.value,
        Some(format!(r#"{{ "{E97}" = 60, "{F3A}" = 100 }}"#))
    );
    let engine = prepared.engine.unwrap();
    let GpuFacts::Known(set) = engine.gpus else {
        unreachable!()
    };
    let limits = set.limits.unwrap();
    assert_eq!((limits.percent(E97), limits.percent(F3A)), (60, 80));
}

fn unread() -> HostGpus {
    panic!("the GPUs must not be read")
}

/// `all` and `--unset` remove the key on any backend without reading the
/// GPUs; a list needs managed llama.cpp on Linux.
#[test]
fn all_removes_the_key_and_a_list_needs_managed_llama_on_linux() {
    assert_eq!(prepare(&llama(), None, unread), Ok(Prepared::default()));
    assert_eq!(prepared("all", unread), Ok(Prepared::default()));
    assert_eq!(prepared("\"all\"", unread), Ok(Prepared::default()));
    assert_eq!(
        prepare(&Settings::default(), Some("all"), unread),
        Ok(Prepared::default())
    );
    assert_eq!(
        prepare(&Settings::default(), Some("0"), unread),
        Err(
            "capacity.gpus applies to managed llama.cpp on Linux, which runs on NVIDIA GPUs; \
             it changes nothing for this backend"
                .into()
        )
    );
    assert_eq!(
        prepared("0", || HostGpus::Unsupported),
        Err(
            "capacity.gpus applies to managed llama.cpp on Linux, which runs on NVIDIA GPUs; \
             it changes nothing on this host"
                .into()
        )
    );
}

/// Indexes, prefixes of at least 8 hexadecimal digits, full UUIDs and TOML
/// arrays all become the full UUIDs, lowercase and sorted, with notes for
/// a choice of every listed GPU and for UUIDs the driver does not list.
#[test]
fn every_input_form_saves_full_uuids() {
    let gpu_1 = prepared("1", two).unwrap();
    assert_eq!(
        gpu_1.value.as_deref(),
        Some(format!("[\"{F3A}\"]").as_str())
    );
    assert_eq!(
        gpu_1.engine.as_ref().map(|choice| choice.label.as_str()),
        Some("GPU 1 (GPU-f3a81c52…)")
    );
    assert!(gpu_1.notes.is_empty());

    let both = prepared("1, 0", two).unwrap();
    assert_eq!(
        both.value.as_deref(),
        Some(format!("[\"{E97}\", \"{F3A}\"]").as_str())
    );
    assert_eq!(
        both.engine.as_ref().map(|choice| choice.label.as_str()),
        Some("GPU 0 (GPU-e97ced9a…) and GPU 1 (GPU-f3a81c52…)")
    );
    assert_eq!(
        both.notes,
        [
            "capacity.gpus names every GPU this host lists; a GPU added later is not used until \
          you add it. Use all to include new GPUs automatically."
        ]
    );

    // The labels `quip doctor` and `quip probe --plan` print name a GPU
    // by the start of its UUID.
    for prefix in [
        "GPU-e97ced9a",
        "GPU-E97CED9A-8975",
        "GPU-e97ced9a…",
        "GPU-e97ced9a...",
        "GPU 0 (GPU-e97ced9a…)",
        "GPU 7 (GPU-e97ced9a…)",
        "[\"GPU 0 (GPU-e97ced9a…)\"]",
    ] {
        assert_eq!(
            prepared(prefix, two).unwrap().value.as_deref(),
            Some(format!("[\"{E97}\"]").as_str()),
            "{prefix}"
        );
    }
    let array = format!("[\"{}\", '{ABSENT}',]", F3A.to_ascii_uppercase());
    let listed = prepared(&array, two).unwrap();
    assert_eq!(
        listed.value.as_deref(),
        Some(format!("[\"{ABSENT}\", \"{F3A}\"]").as_str())
    );
    assert_eq!(
        listed.notes,
        ["GPU-0b3c56a1… is not listed by the NVIDIA driver; it is used when it appears."]
    );
    assert_eq!(
        listed.engine.as_ref().map(|choice| choice.label.as_str()),
        Some("GPU 1 (GPU-f3a81c52…)")
    );
}

/// Each refusal names what is wrong, and a choice must keep at least one
/// GPU this host can use.
#[test]
fn a_choice_without_a_usable_gpu_or_with_an_unknown_one_is_refused() {
    assert_eq!(
        prepared("2", two),
        Err("capacity.gpus: no GPU has index 2; this host lists GPU 0 and GPU 1".into())
    );
    assert_eq!(
        prepared("GPU-e97c", two),
        Err(
            "capacity.gpus: GPU-e97c matches no listed GPU; give its full UUID to choose a \
             GPU that is not installed now"
                .into()
        )
    );
    assert_eq!(
        prepared("GPU-0b3c56a1", two),
        Err(
            "capacity.gpus: GPU-0b3c56a1 matches no listed GPU; give its full UUID to choose \
             a GPU that is not installed now"
                .into()
        )
    );
    assert_eq!(
        prepared("GPU 1 (GPU-0b3c56a1…)", two),
        Err(
            "capacity.gpus: GPU 1 (GPU-0b3c56a1…) matches no listed GPU; give its full UUID \
             to choose a GPU that is not installed now"
                .into()
        )
    );
    assert_eq!(
        prepared("GPU-e97c…", two),
        Err(
            "capacity.gpus: GPU-e97c… matches no listed GPU; give its full UUID to choose a \
             GPU that is not installed now"
                .into()
        )
    );
    assert_eq!(
        prepared(ABSENT, two),
        Err(
            "capacity.gpus must include at least one GPU this host can use: GPU 0 \
             (GPU-e97ced9a…) or GPU 1 (GPU-f3a81c52…)"
                .into()
        )
    );
    assert_eq!(
        prepared("fast", two),
        Err(
            "capacity.gpus takes all, nvidia-smi indexes such as 0,1, or GPU UUIDs such as \
             GPU-e97ced9a, not \"fast\""
                .into()
        )
    );
    assert_eq!(
        prepared("[]", two),
        Err("capacity.gpus must name at least one GPU, or be \"all\"".into())
    );
    assert_eq!(
        prepared("[\"GPU-e97ced9a\"", two),
        Err("capacity.gpus must be \"all\" or a list of GPU UUIDs".into())
    );

    // A GPU that cannot run the model is refused even beside one that can.
    let three = || {
        HostGpus::Read(Ok(read(
            vec![
                rtx_4090(E97),
                rtx_4090(F3A),
                device(C1D, "NVIDIA GeForce GTX 1080", "6.1", 8_192),
            ],
            Some(vec![row(E97, 0), row(F3A, 1), row(C1D, 2)]),
        )))
    };
    assert_eq!(
        prepared("0,2", three),
        Err("capacity.gpus: GPU 2 cannot run the model: compute 6.1, needs 8.9".into())
    );
    // So is one in MIG mode, which only the details show.
    let mig = || {
        let mut details = vec![row(E97, 0), row(F3A, 1)];
        details[0].mig_enabled = Some(true);
        HostGpus::Read(Ok(read(vec![rtx_4090(E97), rtx_4090(F3A)], Some(details))))
    };
    assert_eq!(
        prepared("0", mig),
        Err("capacity.gpus: GPU 0 cannot run the model: MIG enabled".into())
    );
    // A host none of whose GPUs can run the model says so.
    let none = || {
        HostGpus::Read(Ok(read(
            vec![device(C1D, "NVIDIA GeForce GTX 1080", "6.1", 8_192)],
            Some(vec![row(C1D, 0)]),
        )))
    };
    assert_eq!(
        prepared(ABSENT, none),
        Err(
            "capacity.gpus must include at least one GPU this host can use, and this host \
             lists none"
                .into()
        )
    );
}

/// Without an inventory, full UUIDs are saved unchecked with a note, and
/// indexes and prefixes are refused.
#[test]
fn an_unreadable_inventory_saves_full_uuids_with_a_note() {
    let failed = || {
        HostGpus::Read(Err(
            "could not run nvidia-smi: timed out after 2 seconds".into()
        ))
    };
    for value in ["0", "GPU-e97ced9a"] {
        assert_eq!(
            prepared(value, failed),
            Err(
                "capacity.gpus: could not list the GPUs (could not run nvidia-smi: timed out \
                 after 2 seconds); give full UUIDs, or all"
                    .into()
            ),
            "{value}"
        );
    }
    assert_eq!(
        prepared(F3A, failed),
        Ok(Prepared {
            value: Some(format!("[\"{F3A}\"]")),
            notes: vec![
                "capacity.gpus was not checked against this host's GPUs, because they could \
                 not be listed (could not run nvidia-smi: timed out after 2 seconds)."
                    .into()
            ],
            engine: None,
        })
    );
    // Without indexes, an index cannot be resolved.
    let unindexed = || HostGpus::Read(Ok(read(vec![rtx_4090(E97), rtx_4090(F3A)], None)));
    assert_eq!(
        prepared("0", unindexed),
        Err("capacity.gpus: could not read the GPU indexes; give UUIDs, or all".into())
    );
}

fn fake_host() -> HostFacts {
    use quip_runtime::capacity::host::{LinuxFacts, PlatformFacts, linux::KernelGpu};
    HostFacts {
        os: "linux".into(),
        arch: "x86_64".into(),
        platform: PlatformFacts::Linux(LinuxFacts {
            driver: Some("595.91.07".into()),
            gpus: [E97, F3A]
                .into_iter()
                .map(|uuid| KernelGpu {
                    model: "NVIDIA GeForce RTX 4090".into(),
                    uuid: Some(uuid.into()),
                })
                .collect(),
            ..Default::default()
        }),
    }
}

fn fake_gpus(_: &RuntimePaths, _: &Settings, _: &HostFacts) -> HostGpus {
    two()
}

#[test]
fn the_gpu_note_distinguishes_a_large_pin_from_a_measured_limit() {
    let (_root, paths) = crate::fake_daemon::paths();
    let host = fake_host();
    let mut settings = llama();
    let ExecutionSettings::ManagedLlamaCpp(managed) = &mut settings.execution else {
        unreachable!()
    };
    managed.context_tokens = Some(262_144);
    let engine = prepared("1:85%", two).unwrap().engine.unwrap();
    let note = engine_note(&paths, &settings, &engine, &host);
    assert!(
        note.contains("pinned 262,144-token context may not fit"),
        "{note}"
    );
    let target =
        CapacityTarget::for_installation_on(&settings, &paths.config, &host, &engine.gpus).unwrap();
    write_receipt(
        &paths.state,
        &CapacityReceipt::new(target.profile, 131_072, 1, "fixture probe"),
    )
    .unwrap();
    let measured = engine_note(&paths, &settings, &engine, &host);
    assert!(!measured.contains("may not fit"), "{measured}");
    assert!(measured.contains("when it is next idle"), "{measured}");
}

/// `quip settings set capacity.gpus 1` saves the GPU's UUID and `all`
/// removes the key again, so the file reads as it did. The receipt's note
/// gives the context the choice runs at until a probe measures it.
#[tokio::test]
async fn settings_set_saves_the_chosen_uuids_and_all_removes_them() {
    let (_root, paths) = crate::fake_daemon::paths();
    let store = SettingsStore::open(&paths.config).unwrap();
    let initial = store.initialize(llama()).unwrap();
    let set = |value: &str| {
        super::super::SettingsAction::Set(super::super::SetSetting {
            path: "capacity.gpus".into(),
            value: Some(value.into()),
            unset: false,
            expected: super::super::Expected::default(),
        })
    };
    super::super::run_with(paths.clone(), set("1"), fake_host, fake_gpus)
        .await
        .unwrap();
    let saved = store.load().unwrap();
    assert_eq!(saved.settings.capacity.gpus, GpuChoice::listed([F3A]));
    assert!(
        saved.toml.contains(&format!("gpus = [\"{F3A}\"]")),
        "{}",
        saved.toml
    );
    let refused = super::super::run_with(paths.clone(), set("7"), fake_host, fake_gpus)
        .await
        .unwrap_err();
    assert_eq!(
        refused.to_string(),
        "capacity.gpus: no GPU has index 7; this host lists GPU 0 and GPU 1"
    );

    let host = fake_host();
    let engine = prepared("1", two).unwrap().engine.unwrap();
    assert_eq!(engine.gpus.known().unwrap().used, [F3A]);
    let note = engine_note(&paths, &saved.settings, &engine, &host);
    assert_eq!(
        note,
        "capacity.gpus: the engine switches to GPU 1 (GPU-f3a81c52…) when it is next idle. Quip uses a context of 131,072 tokens."
    );
    let target =
        CapacityTarget::for_installation_on(&saved.settings, &paths.config, &host, &engine.gpus)
            .unwrap();
    write_receipt(
        &paths.state,
        &CapacityReceipt::new(target.profile, 184_320, 1, "fixture probe"),
    )
    .unwrap();
    assert_eq!(
        engine_note(&paths, &saved.settings, &engine, &host),
        "capacity.gpus: the engine switches to GPU 1 (GPU-f3a81c52…) when it is next idle."
    );

    super::super::run_with(paths.clone(), set("0:1%,1"), fake_host, fake_gpus)
        .await
        .unwrap();
    let saved = store.load().unwrap().settings;
    assert_eq!(saved.capacity.gpus.percent(E97), 1);
    assert_eq!(saved.capacity.gpus.percent(F3A), 100);
    let selected = prepared("0:1%,1", two).unwrap().engine.unwrap();
    assert_eq!(selected.gpus, engine.gpus);
    assert!(!engine_note(&paths, &saved, &selected, &host).contains("tokens"));

    super::super::run_with(paths.clone(), set("0:75%,1"), fake_host, fake_gpus)
        .await
        .unwrap();
    let budgeted = store.load().unwrap();
    assert_eq!(
        budgeted.settings.capacity.gpus,
        GpuChoice::budgets([(E97.to_owned(), 75), (F3A.to_owned(), 100)].into())
    );

    super::super::run_with(paths.clone(), set("all"), fake_host, fake_gpus)
        .await
        .unwrap();
    // Apart from its revision, the file reads as it did.
    let without_revision = |toml: &str| {
        toml.lines()
            .filter(|line| !line.starts_with("revision = "))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(
        without_revision(&store.load().unwrap().toml),
        without_revision(&initial.toml)
    );
}

#[test]
fn percentages_resolve_by_uuid_and_zero_excludes_a_card() {
    let limits = prepared("1, GPU-e97ced9a:67%", two).unwrap();
    assert_eq!(
        limits.value,
        Some(format!(r#"{{ "{E97}" = 67, "{F3A}" = 100 }}"#))
    );
    let engine = limits.engine.unwrap();
    assert!(engine.label.contains("67% VRAM"));
    let GpuFacts::Known(set) = engine.gpus else {
        panic!("missing GPU facts");
    };
    let caps = set.limits.unwrap();
    assert_eq!(caps.percent(E97), 67);
    assert_eq!(caps.percent(F3A), 100);
    assert_eq!(
        prepared("0:0%,1:100", two).unwrap(),
        prepared("1", two).unwrap()
    );
    assert!(prepared("0:0,1:0", two).is_err());
    assert!(prepared("0:0, GPU-e97ced9a:77", two).is_err());
    for invalid in ["0:", "0:101%", "0:1.5", "1:-1", "0:abc"] {
        assert!(prepared(invalid, unread).is_err(), "{invalid}");
    }
    let offline = prepared(&format!("{F3A}:68"), || {
        HostGpus::Read(Err("offline".into()))
    })
    .unwrap();
    assert_eq!(offline.value, Some(format!(r#"{{ "{F3A}" = 68 }}"#)));
    assert!(offline.engine.is_none());
}

#[test]
fn the_gpu_note_checks_the_verified_tier_even_without_a_limit() {
    let (_root, paths) = crate::fake_daemon::paths();
    let mut settings = llama();
    let model = settings.execution.managed_model().unwrap();
    let directory = settings
        .model_storage
        .destination(&paths.config, model)
        .unwrap();
    quip_runtime::engine::llama_weights::sparse_tier_fixture(
        &paths.config,
        model,
        &directory,
        "Q4_K_M",
    );
    let engine = prepared("0", two).unwrap().engine.unwrap();
    let note = engine_note(&paths, &settings, &engine, &fake_host());
    assert!(note.contains("add a GPU"), "{note}");
    assert!(!note.contains("32,768"));
    settings.capacity.allow_partial_offload = true;
    let note = engine_note(&paths, &settings, &engine, &fake_host());
    assert!(!note.contains("add a GPU"), "{note}");
}

#[test]
fn tiny_limits_do_not_advertise_the_minimum_context() {
    let (_root, paths) = crate::fake_daemon::paths();
    for limits in ["0:1%", "0:1%,1:1%"] {
        let engine = prepared(limits, two).unwrap().engine.unwrap();
        let note = engine_note(&paths, &llama(), &engine, &fake_host());
        assert!(note.contains("Increase the VRAM budget"), "{note}");
        assert!(!note.contains("32,768"));
    }
}

#[test]
fn a_tiny_positive_share_stays_saved_and_the_receipt_explains_the_launch() {
    let (_root, paths) = crate::fake_daemon::paths();
    let settings = llama();
    let host = fake_host();
    let saved = prepared("0,1:1%", two).unwrap();
    assert_eq!(
        saved.value,
        Some(format!(r#"{{ "{E97}" = 100, "{F3A}" = 1 }}"#))
    );
    assert!(saved.notes.iter().any(|note| note.contains(
        "Skipping GPU 1 (GPU-f3a81c52…) because its 1% VRAM limit is too small for a split."
    )));
    let engine = saved.engine.unwrap();
    assert_eq!(engine.gpus.known().unwrap().used, [E97]);
    let note = engine_note(&paths, &settings, &engine, &host);
    assert!(
        note.contains("GPU 0 (GPU-e97ced9a…) at 100% VRAM"),
        "{note}"
    );
    assert!(note.contains("131,072 tokens"), "{note}");
    for value in ["0,1:0%", "0,1:60%", "1:1%"] {
        let other = prepared(value, two).unwrap();
        assert!(other.notes.iter().all(|note| !note.contains("Skipping")));
    }
}

#[test]
fn a_partial_budget_must_cover_the_pin_even_when_the_minimum_fits() {
    let (_root, paths) = crate::fake_daemon::paths();
    let mut settings = llama();
    let ExecutionSettings::ManagedLlamaCpp(managed) = &mut settings.execution else {
        unreachable!()
    };
    managed.context_tokens = Some(131_072);
    let note = |limits| {
        let engine = prepared(limits, two).unwrap().engine.unwrap();
        engine_note(&paths, &settings, &engine, &fake_host())
    };
    assert!(note("0:85%").contains("pinned 131,072-token context may not fit"));
    assert!(note("0:95%").contains("uses a context of 131,072 tokens"));
    assert!(note("0:1%,1").contains("uses a context of 131,072 tokens"));
    let tiny = note("0:1%,1:99%");
    assert!(tiny.contains("0% to skip this card"), "{tiny}");
    assert!(tiny.contains("pinned at 131,072 tokens"), "{tiny}");
}
