use super::*;
use quip_runtime::{
    SettingsStore,
    capacity::{
        CapacityReceipt, ReceiptLookup,
        host::{
            EligibilityOptions, LinuxFacts, PlatformFacts,
            gpu::{parse_details, parse_devices},
            linux::KernelGpu,
        },
        read_receipt,
        validations::record_validation,
    },
};

const FIRST: &str = "GPU-e97ced9a-8975-3c69-2ee4-b5506c58b591";
const SECOND: &str = "GPU-f3a81c52-1d2e-4f7a-9c11-2e5d6f708192";
const MISSING: &str = "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192";
const LEGACY: &str = "GPU-1c2d3e4f-0000-4000-8000-000000000001";

fn settings() -> Settings {
    Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(Default::default()),
        ..Settings::default()
    }
}

fn host() -> HostFacts {
    HostFacts {
        os: "linux".into(),
        arch: "x86_64".into(),
        platform: PlatformFacts::Linux(LinuxFacts {
            memory_total_kib: Some(130_000_000),
            cpu: None,
            gpus: [FIRST, SECOND]
                .into_iter()
                .map(|uuid| KernelGpu {
                    model: "NVIDIA GeForce RTX 4090".into(),
                    uuid: Some(uuid.into()),
                })
                .collect(),
            driver: Some("595.91.07".into()),
        }),
    }
}

fn devices(choice: GpuChoice, extra: bool) -> DetectedGpus {
    let mut devices = parse_devices(&format!(
        "{FIRST},NVIDIA GeForce RTX 4090,8.9,24564,595.91.07\n{SECOND},NVIDIA GeForce RTX 4090,8.9,24564,595.91.07"
    ));
    if extra {
        devices.extend(parse_devices(&format!(
            "{LEGACY},NVIDIA GTX 1080,6.1,8192,595.91.07"
        )));
    }
    let mut details = parse_details(&format!(
        "{FIRST},Default,[N/A],Disabled,1,00000000:02:00.0\n{SECOND},Default,[N/A],Disabled,0,00000000:01:00.0\n{LEGACY},Default,[N/A],Disabled,2,00000000:03:00.0"
    ));
    details.retain(|row| extra || row.uuid != LEGACY);
    DetectedGpus {
        selection: LLAMA_GPU.select_all(
            &devices,
            Some(&details),
            EligibilityOptions::default(),
            &choice,
        ),
        devices,
        details: Some(details),
        choice,
    }
}

#[test]
fn the_reserve_limits_the_all_devices_preview_without_changing_the_slider_totals() {
    let (_root, paths) = crate::fake_daemon::paths();
    let mut settings = settings();
    let ExecutionSettings::ManagedLlamaCpp(managed) = &mut settings.execution else {
        unreachable!()
    };
    managed.os_reserve_percent = 20;
    let model = managed.model.clone();
    let read = devices(settings.effective_gpus(), false);
    let inventory = view(paths, settings, host(), read, None);
    assert_eq!(inventory.rows[0].memory_total_mib, Some(24_564));
    let all = (inventory.capacity)(&GpuDraft::All, &model).note;
    let explicit = GpuDraft::Budgets([(FIRST.into(), 80), (SECOND.into(), 80)].into());
    assert!(all.contains("at most 80%"));
    assert_eq!(all, (inventory.capacity)(&explicit, &model).note);
}

#[test]
fn the_picker_orders_by_device_index_and_never_prints_full_ids() {
    let read = devices(GpuChoice::listed([FIRST, MISSING]), true);
    let rows = rows(&read);
    assert_eq!(
        rows.iter().map(|row| row.uuid.as_str()).collect::<Vec<_>>(),
        [SECOND, FIRST, LEGACY, MISSING]
    );
    assert_eq!(
        rows[0].description,
        "NVIDIA GeForce RTX 4090 · GPU-f3a81c52…"
    );
    assert_eq!(rows[0].memory_total_mib, Some(24_564));
    assert!(matches!(rows[0].availability, GpuAvailability::Eligible));
    assert!(matches!(
        rows[2].availability,
        GpuAvailability::Ineligible(_)
    ));
    assert!(matches!(rows[3].availability, GpuAvailability::Missing));
    assert_eq!(rows[3].label, "GPU-0b3c56a1…");
    assert!(rows.iter().all(|row| !row.description.contains(&row.uuid)));
}

#[test]
fn check_the_live_inventory_again_before_writing() {
    for ids in [vec![FIRST], vec![SECOND, MISSING]] {
        check(&devices(GpuChoice::listed(ids), true)).unwrap();
    }
    check(&devices(GpuChoice::All, true)).unwrap();
    assert!(
        check(&devices(GpuChoice::listed([LEGACY, FIRST]), true))
            .unwrap_err()
            .contains("GPU 2")
    );
    assert!(
        check(&devices(GpuChoice::listed([MISSING]), false))
            .unwrap_err()
            .contains("at least one GPU")
    );
}

#[test]
fn only_the_linux_managed_backend_offers_the_gpu_draft() {
    let mut other = Settings::default();
    assert_eq!(draft(&other), None);
    assert!(apply(&mut other, Some(&GpuDraft::All)).is_err());
    let mut settings = settings();
    settings.capacity.gpus = GpuChoice::Listed(vec![SECOND.into(), FIRST.into()]);
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        let saved = draft(&settings).unwrap();
        assert_eq!(saved, GpuDraft::Listed(vec![FIRST.into(), SECOND.into()]));
        apply(&mut settings, Some(&saved)).unwrap();
        // Reading and saving another setting keeps even a hand-written order.
        assert_eq!(
            settings.capacity.gpus,
            GpuChoice::Listed(vec![SECOND.into(), FIRST.into()])
        );
        apply(&mut settings, Some(&GpuDraft::All)).unwrap();
        assert!(settings.capacity.gpus.is_all());
        assert!(apply(&mut settings, Some(&GpuDraft::Listed(vec![]))).is_err());
    } else {
        assert_eq!(draft(&settings), None);
        assert!(apply(&mut settings, Some(&GpuDraft::All)).is_err());
    }
}

#[test]
fn only_a_matching_choice_shows_a_measurement_and_a_floor_stays_provisional() {
    let (_root, paths) = crate::fake_daemon::paths();
    let mut settings = settings();
    let model = settings.execution.managed_model().unwrap().to_owned();
    let choice = GpuChoice::listed([FIRST]);
    settings.capacity.gpus = choice.clone();
    let host = host();
    let read = devices(choice, false);
    let set = read.facts();
    let target = CapacityTarget::for_installation_on(
        &settings,
        &paths.config,
        &host,
        &GpuFacts::Known(set.clone()),
    )
    .unwrap();
    let receipt = CapacityReceipt::new(
        target.profile.clone(),
        327_680,
        1_796_774_400_000,
        "probe fixture",
    );
    let facts = host.fingerprint_facts();
    record_validation(
        &paths.state,
        &facts,
        &receipt,
        &facts,
        Some(&set.used),
        true,
    )
    .unwrap();
    let inventory = view(paths.clone(), settings, host, read, None);
    assert!(inventory.hardware_probe.contains("327,680"));
    let single = (inventory.capacity)(&GpuDraft::Listed(vec![FIRST.into()]), &model);
    assert!(single.note.contains("2026-12-09"));
    let skipped = |a, b| {
        let draft = GpuDraft::Budgets([(FIRST.into(), a), (SECOND.into(), b)].into());
        (inventory.capacity)(&draft, &model).note
    };
    let restored = skipped(100, 1);
    assert!(restored.contains("1% VRAM limit"), "{restored}");
    assert!(restored.ends_with(&single.note), "{restored}");
    let wrong_card = skipped(1, 100);
    assert!(!wrong_card.contains("2026-12-09"), "{wrong_card}");
    assert!(wrong_card.contains("131,072"), "{wrong_card}");
    let tight = (inventory.capacity)(&GpuDraft::Budgets([(FIRST.to_owned(), 1)].into()), &model);
    assert!(
        tight.note.contains("Increase the VRAM budget"),
        "{}",
        tight.note
    );
    assert!(!tight.note.contains("32,768"));
    let small_pair = (inventory.capacity)(
        &GpuDraft::Budgets([(FIRST.to_owned(), 1), (SECOND.to_owned(), 1)].into()),
        &model,
    );
    assert!(
        small_pair.note.contains("Increase the VRAM budget"),
        "{}",
        small_pair.note
    );
    assert!(!tight.note.contains("327,680"), "{}", tight.note);
    assert!(!tight.note.contains("2026-12-09"), "{}", tight.note);
    let split = (inventory.capacity)(&GpuDraft::All, &model);
    assert!(split.note.contains("327,680"), "{}", split.note);
    assert!(split.note.contains("on 1 GPU"));
    assert!(split.note.contains("estimates"));
    let other = (inventory.capacity)(&GpuDraft::Listed(vec![SECOND.into()]), &model);
    assert!(other.note.contains("131,072"));
    assert!(matches!(
        read_receipt(&paths.state, &target.profile),
        ReceiptLookup::Missing
    ));
}

#[test]
fn the_preview_skips_only_shares_below_the_minimum_across_all_tiers() {
    let (_root, paths) = crate::fake_daemon::paths();
    let mut settings = settings();
    let model = settings.execution.managed_model().unwrap().to_owned();
    settings.capacity.gpus = GpuChoice::budgets([(FIRST.into(), 5), (SECOND.into(), 100)].into());
    let read = devices(settings.capacity.gpus.clone(), false);
    let saved = from_choice(&read.choice);
    assert_eq!(choice(&saved), settings.capacity.gpus);
    check(&read).unwrap();
    let inventory = view(paths, settings, host(), read, None);
    assert_eq!(inventory.rows.len(), 2);
    assert!(
        inventory
            .rows
            .iter()
            .all(|row| matches!(row.availability, GpuAvailability::Eligible)
                && row.memory_total_mib == Some(24_564))
    );
    let note = |first, second| {
        let draft = GpuDraft::Budgets([(FIRST.into(), first), (SECOND.into(), second)].into());
        (inventory.capacity)(&draft, &model).note
    };

    // Driver indices are reversed. At 5%, 1,228 MiB covers the last
    // block and output but misses the first block and projector.
    let first = (inventory.capacity)(&saved, &model).note;
    assert_eq!(first, note(5, 100));
    assert!(
        first.contains("Skipping GPU 1 (GPU-e97ced9a…) because its 5%"),
        "{first}"
    );
    assert!(!first.contains(FIRST));
    let last = note(100, 4);
    assert!(
        last.contains("Skipping GPU 0 (GPU-f3a81c52…) because its 4%"),
        "{last}"
    );
    for skipped in [first, last, note(100, 1), note(1, 100)] {
        assert!(skipped.contains("1 × 128K"), "{skipped}");
        assert!(skipped.contains("estimates 131,072"), "{skipped}");
        assert!(!skipped.contains("skip this card"), "{skipped}");
    }
    for other in [note(100, 5), note(6, 100), note(100, 0), note(75, 75)] {
        assert!(!other.contains("Skipping"), "{other}");
    }
}

#[test]
fn a_middle_card_must_fit_at_least_one_block() {
    const THIRD: &str = "GPU-f8a81c52-1d2e-4f7a-9c11-2e5d6f708192";
    let (_root, paths) = crate::fake_daemon::paths();
    let settings = settings();
    let model = settings.execution.managed_model().unwrap().to_owned();
    let mut host = host();
    let PlatformFacts::Linux(linux) = &mut host.platform else {
        unreachable!()
    };
    linux.gpus.push(KernelGpu {
        model: "NVIDIA GeForce RTX 4090".into(),
        uuid: Some(THIRD.into()),
    });
    let mut read = devices(GpuChoice::All, false);
    read.devices.extend(parse_devices(&format!(
        "{THIRD},NVIDIA GeForce RTX 4090,8.9,24564,595.91.07"
    )));
    read.details
        .as_mut()
        .unwrap()
        .extend(parse_details(&format!(
            "{THIRD},Default,[N/A],Disabled,2,00000000:03:00.0"
        )));
    read.selection = LLAMA_GPU.select_all(
        &read.devices,
        read.details.as_deref(),
        EligibilityOptions::default(),
        &read.choice,
    );
    let inventory = view(paths, settings, host, read, None);
    let note = |middle| {
        let draft = GpuDraft::Budgets(
            [
                (FIRST.into(), 100),
                (SECOND.into(), middle),
                (THIRD.into(), 100),
            ]
            .into(),
        );
        (inventory.capacity)(&draft, &model).note
    };
    let capped = note(1);
    assert!(capped.contains("At 1%, GPU-f3a81c52…"), "{capped}");
    for other in [note(0), note(3)] {
        assert!(!other.contains("skip this card"), "{other}");
    }
}

#[test]
fn an_installed_q4_needs_both_cards_even_at_full_budget() {
    let (_root, paths) = crate::fake_daemon::paths();
    let settings = settings();
    let model = settings.execution.managed_model().unwrap().to_owned();
    let directory = settings
        .model_storage
        .destination(&paths.config, &model)
        .unwrap();
    let inventory = view(
        paths.clone(),
        settings.clone(),
        host(),
        devices(GpuChoice::All, false),
        None,
    );
    let draft = GpuDraft::Budgets([(FIRST.into(), 100), (SECOND.into(), 5)].into());
    let earlier = (inventory.capacity)(&draft, &model);
    assert!(!earlier.note.contains("skip this card"), "{}", earlier.note);

    // A single-card estimate must ignore a split receipt. A measurement
    // for the right card applies only until the installed tier changes.
    let record = |choice| {
        let facts = GpuFacts::Known(devices(choice, false).facts());
        let target =
            CapacityTarget::for_installation_on(&settings, &paths.config, &host(), &facts).unwrap();
        quip_runtime::capacity::write_receipt(
            &paths.state,
            &CapacityReceipt::new(target.profile, 184_320, 1, "fixture probe"),
        )
        .unwrap();
    };
    let tiny = GpuDraft::Budgets([(FIRST.into(), 100), (SECOND.into(), 1)].into());
    record(GpuChoice::All);
    assert!(
        (inventory.capacity)(&tiny, &model)
            .note
            .contains("estimates 131,072")
    );
    record(GpuChoice::listed([FIRST]));
    assert!((inventory.capacity)(&tiny, &model).note.contains("184,320"));
    quip_runtime::engine::llama_weights::sparse_tier_fixture(
        &paths.config,
        &model,
        &directory,
        "Q4_K_M",
    );
    let one = (inventory.capacity)(&GpuDraft::Listed(vec![FIRST.into()]), &model);
    assert!(one.note.contains("add a GPU"), "{}", one.note);
    assert!(!one.note.contains("32,768"));
    let warning = (inventory.capacity)(&tiny, &model).note;
    assert!(!warning.contains("184,320"), "{warning}");
    assert!(warning.contains("Skipping GPU 0"), "{warning}");
    assert!(warning.ends_with(&one.note), "{warning}");
    let both = (inventory.capacity)(&GpuDraft::All, &model);
    assert!(both.note.contains("262,144"), "{}", both.note);
    // Q4's last block and output exceed the same 5% that covered Q3.
    let split = (inventory.capacity)(&draft, &model);
    assert!(
        split.note.contains("At 5%, GPU-f3a81c52…"),
        "{}",
        split.note
    );
}

#[test]
fn gpu_status_never_substitutes_the_checked_set_for_an_unknown_running_set() {
    let mut status = EngineStatus {
        backend: EngineBackend::LlamaCpp,
        inhibited: false,
        process_id: Some(42),
        activity: None,
        affected_runs: vec![],
        gpu_wait: Some("waiting for another job".into()),
        probe: None,
        gpus: vec![],
        next_gpus: None,
        gpu_switch_error: None,
        gpu_budgets: Vec::new(),
        assignments: Vec::new(),
        pool: None,
    };
    let read = devices(GpuChoice::All, false);
    let rows = rows(&read);
    assert_eq!(active(&status, &rows), None);
    assert_eq!(active(&status, &rows[..1]), Some(vec!["GPU 0".into()]));
    status.gpus = vec!["GPU 1 (GPU-e97ced9a…)".into()];
    assert_eq!(active(&status, &rows), Some(vec!["GPU 1".into()]));
    status.next_gpus = Some(quip_types::NextGpus {
        gpus: vec!["GPU 0 (GPU-f3a81c52…)".into()],
        waiting_for: "nothing to use the engine".into(),
        blocked: None,
    });
    let (_root, paths) = crate::fake_daemon::paths();
    let inventory = view(
        paths.clone(),
        settings(),
        host(),
        read,
        Some(status.clone()),
    );
    assert!(inventory.pending.unwrap().contains("Switching to GPU 0"));
    assert!(inventory.error.is_none());

    let missing = devices(GpuChoice::listed([MISSING]), false);
    let reason = missing.selection.unusable_choice(&missing.choice).unwrap();
    assert!(reason.contains("GPU-0b3c56a1…"));
    for (read, blocked) in [
        (missing, reason),
        (
            devices(GpuChoice::All, false),
            "The NVIDIA driver could not list the GPUs. Check the driver or choose other GPUs."
                .into(),
        ),
    ] {
        // The daemon may have failed its read even if the picker succeeds.
        let pending = status.next_gpus.as_mut().unwrap();
        pending.gpus.clear();
        pending.blocked = Some(blocked.clone());
        let mut saved = settings();
        saved.capacity.gpus = read.choice.clone();
        let inventory = view(paths.clone(), saved, host(), read, Some(status.clone()));
        assert_eq!(inventory.pending, Some(blocked));
    }
}

#[tokio::test]
async fn a_gpu_only_edit_saves_live_and_keeps_other_settings() {
    use super::super::{EditSession, draft as edit};
    use quip_tui::settings::SaveControl;
    let (_root, paths) = crate::fake_daemon::paths();
    let original = settings();
    if !supported(&original) {
        return;
    }
    let store = SettingsStore::open(&paths.config).unwrap();
    let original = store.initialize(original).unwrap();
    let session = EditSession::new(
        paths,
        store.clone(),
        Some(original.stamp),
        original.settings.clone(),
        Some(1),
    );
    let mut fields = edit(&original.settings);
    fields.gpus = Some(GpuDraft::Listed(vec![SECOND.into()]));
    let desired = session.candidate(&fields).unwrap();
    check(&devices(desired.capacity.gpus.clone(), false)).unwrap();
    let (result, stamp) = session
        .save_candidate(Some(desired), &SaveControl::new().0, |_, _, _| {
            panic!("GPU changes must not request a restart")
        })
        .await
        .unwrap();
    assert!(result.retry.is_none());
    let saved = store.load().unwrap();
    let mut expected = original.settings;
    expected.revision += 1;
    expected.capacity.gpus = GpuChoice::listed([SECOND]);
    assert_eq!(saved.settings, expected);
    assert_eq!(stamp.as_ref(), Some(&saved.stamp));
    assert_eq!(session.baseline(), (stamp, expected));
}

#[test]
fn budgets_use_physical_vram_keep_absent_ids_and_normalize_full_limits() {
    let limits =
        std::collections::BTreeMap::from([(FIRST.to_owned(), 75), (MISSING.to_owned(), 40)]);
    let chosen = GpuChoice::budgets(limits.clone());
    let read = devices(chosen.clone(), false);
    let rows = rows(&read);
    assert_eq!(rows[1].uuid, FIRST);
    assert_eq!(rows[1].memory_total_mib, Some(24_564));
    assert_eq!(rows[2].uuid, MISSING);
    assert_eq!(rows[2].memory_total_mib, None);
    let mut settings = settings();
    if !supported(&settings) {
        return;
    }
    let edit = GpuDraft::Budgets(limits);
    apply(&mut settings, Some(&edit)).unwrap();
    assert_eq!(settings.capacity.gpus, chosen);
    assert_eq!(draft(&settings), Some(edit));
    let full = GpuDraft::Budgets([(FIRST.to_ascii_uppercase(), 100)].into());
    apply(&mut settings, Some(&full)).unwrap();
    assert_eq!(settings.capacity.gpus, GpuChoice::listed([FIRST]));
    for invalid in [0, 101] {
        let bad = GpuDraft::Budgets([(FIRST.to_owned(), invalid)].into());
        assert!(apply(&mut settings, Some(&bad)).is_err());
        assert_eq!(settings.capacity.gpus, GpuChoice::listed([FIRST]));
    }
}

#[test]
fn unqualified_cards_do_not_advertise_shared_windows() {
    let (_root, paths) = crate::fake_daemon::paths();
    let mut settings = settings();
    let ExecutionSettings::ManagedLlamaCpp(managed) = &mut settings.execution else {
        unreachable!()
    };
    managed.allow_unqualified_gpu = true;
    let model = managed.model.clone();
    let mut read = devices(GpuChoice::All, false);
    for gpu in &mut read.devices {
        gpu.name = "NVIDIA GeForce RTX 3090".into();
    }
    read.selection = LLAMA_GPU.select_all(
        &read.devices,
        read.details.as_deref(),
        managed.gpu_options(),
        &GpuChoice::All,
    );
    assert_eq!(read.selection.launched().len(), 2);
    assert!(
        read.selection
            .launched()
            .iter()
            .all(|card| card.unqualified)
    );
    let inventory = view(paths, settings, host(), read, None);
    let plan = (inventory.capacity)(&GpuDraft::All, &model);
    assert!(plan.note.contains("tokens"), "{}", plan.note);
    assert!(!plan.note.contains("Estimated fit"), "{}", plan.note);
}

#[test]
fn a_configured_window_is_not_evidence_that_it_fits_the_new_limits() {
    let (_root, paths) = crate::fake_daemon::paths();
    let mut settings = settings();
    let ExecutionSettings::ManagedLlamaCpp(managed) = &mut settings.execution else {
        unreachable!()
    };
    managed.context_tokens = Some(262_144);
    let model = managed.model.clone();
    let inventory = view(
        paths,
        settings,
        host(),
        devices(GpuChoice::All, false),
        None,
    );
    // These budgets cover the minimum window but cannot fit the full pin.
    for limits in [
        GpuDraft::Budgets([(FIRST.into(), 85)].into()),
        GpuDraft::Budgets([(FIRST.into(), 100), (SECOND.into(), 1)].into()),
        GpuDraft::Budgets([(FIRST.into(), 50), (SECOND.into(), 50)].into()),
    ] {
        let note = (inventory.capacity)(&limits, &model).note;
        assert!(
            note.contains("pinned 262,144-token context may not fit"),
            "{note}"
        );
        assert!(!note.contains("Estimated fit"), "{note}");
    }
    let full = (inventory.capacity)(&GpuDraft::All, &model).note;
    assert!(full.contains("2 × 256K + 1 × 128K"), "{full}");
    assert!(full.contains("pinned at 262,144"), "{full}");
}

#[test]
fn preview_reprices_each_slider_and_obeys_the_per_chat_ceiling() {
    let (_root, paths) = crate::fake_daemon::paths();
    let mut settings = settings();
    let model = settings.execution.managed_model().unwrap().to_owned();
    let inventory = view(
        paths.clone(),
        settings.clone(),
        host(),
        devices(GpuChoice::All, false),
        None,
    );
    let all = (inventory.capacity)(&GpuDraft::All, &model);
    assert!(
        all.note.contains("2 × 256K + 1 × 128K or 5 × 128K"),
        "{}",
        all.note
    );
    let medium = (inventory.capacity)(
        &GpuDraft::Budgets([(FIRST.into(), 75), (SECOND.into(), 75)].into()),
        &model,
    );
    assert!(
        medium.note.contains("2 × 256K or 3 × 128K"),
        "{}",
        medium.note
    );
    let one = (inventory.capacity)(&GpuDraft::Listed(vec![SECOND.into()]), &model);
    assert!(one.note.contains("1 × 128K"), "{}", one.note);
    let ExecutionSettings::ManagedLlamaCpp(managed) = &mut settings.execution else {
        unreachable!()
    };
    managed.context_tokens = Some(131_072);
    let inventory = view(
        paths,
        settings,
        host(),
        devices(GpuChoice::All, false),
        None,
    );
    let pinned = (inventory.capacity)(&GpuDraft::All, &model);
    assert!(pinned.note.contains("5 × 128K"), "{}", pinned.note);
    assert!(!pinned.note.contains("256K"), "{}", pinned.note);
}
