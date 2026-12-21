//! Sparse verified files, synthetic host and memory measurements. No model load.
mod guarded;
mod survey;

use super::{super::paired::Study, *};
use crate::capacity::{
    ReceiptLookup,
    elastic::{Basis, GpuMemory, Measurements, MemoryBudget, ROOT_WINDOW, RootDemand},
    health::{CapacityError, CapacityErrorKind, HealthRecord, write_health},
    host::{
        PlatformFacts,
        gpu::{
            GpuComputeApp, GpuDetails, GpuDevice, GpuFreeMemory, GpuUsage,
            tests::{FIRST, FakeGpus, SECOND, indexed},
        },
    },
    plan::MIB,
    read_receipt,
};
use std::{io, os::unix::fs::PermissionsExt};

fn inventory() -> FakeGpus {
    FakeGpus {
        details: Some(vec![indexed(FIRST, 0), indexed(SECOND, 1)]),
        free: [SECOND, FIRST]
            .map(|uuid| GpuFreeMemory {
                uuid: uuid.into(),
                free_mib: Some(24_000),
            })
            .into(),
        ..two_rtx_4090s()
    }
}

struct ReadPause {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

struct Reader(
    Mutex<FakeGpus>,
    Mutex<Option<ReadPause>>,
    Mutex<Option<ReadPause>>,
);

impl GpuInventory for Reader {
    fn devices(&self) -> io::Result<Vec<GpuDevice>> {
        let pause = self.1.lock().unwrap().take();
        if let Some(pause) = pause {
            let _ = pause.entered.send(());
            let _ = pause.release.blocking_recv();
        }
        self.0.lock().unwrap().devices()
    }
    fn details(&self) -> io::Result<Vec<GpuDetails>> {
        self.0.lock().unwrap().details()
    }
    fn free_memory(&self) -> io::Result<Vec<GpuFreeMemory>> {
        self.0.lock().unwrap().free_memory()
    }
    fn usage(&self) -> io::Result<Vec<GpuUsage>> {
        self.0.lock().unwrap().usage()
    }
    fn compute_apps(&self) -> io::Result<Vec<GpuComputeApp>> {
        let pause = self.2.lock().unwrap().take();
        if let Some(pause) = pause {
            let _ = pause.entered.send(());
            let _ = pause.release.blocking_recv();
        }
        self.0.lock().unwrap().compute_apps()
    }
}

fn setup(root: &Path, choice: GpuChoice) -> (ManagedLlamaPlan, SettingsStore, Arc<Reader>) {
    let (mut plan, _) = two_gpu_plan(root, inventory());
    let mut host = (plan.host)();
    let PlatformFacts::Linux(linux) = &mut host.platform else {
        unreachable!()
    };
    linux.cpu = Some("fixture cpu".into());
    let reader = Arc::new(Reader(
        Mutex::new(inventory()),
        Mutex::new(None),
        Mutex::new(None),
    ));
    plan.settings.capacity.gpus = choice.clone();
    let store = SettingsStore::open(&plan.config_dir).unwrap();
    plan.settings = store.initialize(plan.settings).unwrap().settings;
    linux_provision::sparse_installed_fixture(&plan.state_dir.join(ENVIRONMENTS));
    let plan = plan
        .with_inventory(reader.clone())
        .with_host(Arc::new(move || host.clone()))
        .with_gpu_choice(GpuChoiceReader::new(Some(store.clone()), choice));
    (plan, store, reader)
}

fn budgets(percent: u8) -> GpuChoice {
    GpuChoice::budgets([(FIRST.into(), 98), (SECOND.into(), percent)].into())
}

#[tokio::test]
async fn a_skipped_budget_rechecks_inventory_and_receipts_after_startup() {
    use crate::{
        capacity::host::gpu::tests::THIRD, engine::llama::tests::linux::launch_fixture_worker,
    };

    enum Change {
        Removed,
        Replaced,
        Ineligible,
        Eligible,
        Receipt,
        Reordered,
    }
    for change in [
        Change::Removed,
        Change::Replaced,
        Change::Ineligible,
        Change::Eligible,
        Change::Receipt,
        Change::Reordered,
    ] {
        let unchanged = matches!(change, Change::Reordered);
        let root = tempfile::tempdir().unwrap();
        let choice = GpuChoice::budgets([(FIRST.into(), 100), (SECOND.into(), 1)].into());
        let (plan, _, reader) = setup(root.path(), choice);
        reader.0.lock().unwrap().free.clear();
        if matches!(change, Change::Eligible) {
            reader.0.lock().unwrap().details.as_mut().unwrap()[1].mig_enabled = Some(true);
        }
        let paths = RuntimePaths::new(&plan.state_dir, &plan.config_dir).unwrap();
        let runtime = private(root.path().join("router"));
        let prior = measure_on(&plan, 131_072);
        let changed = crate::capacity::CapacityReceipt::new(
            prior.profile.clone(),
            98_304,
            MEASURED_AT + 1,
            "updated fixture",
        );
        let state = &paths.state;
        let changed = &changed;
        let result = plan
            .start_with(
                &paths,
                false,
                None,
                None,
                |first, others, stores, worker| async move {
                    assert_eq!(first.gpu_reading.as_deref().unwrap().facts().used, [FIRST]);
                    assert_eq!(worker.sequences(), 1);
                    let engine =
                        launch_fixture_worker(first, others, stores, runtime, worker).await?;
                    // The used UUID stays the same in all cases.
                    let mut inventory = reader.0.lock().unwrap();
                    match change {
                        Change::Removed => {
                            inventory.devices.retain(|gpu| gpu.uuid == FIRST);
                            inventory.details = Some(vec![indexed(FIRST, 0)]);
                        }
                        Change::Replaced => {
                            inventory.devices[1].uuid = THIRD.into();
                            inventory.details = Some(vec![indexed(FIRST, 0), indexed(THIRD, 1)]);
                        }
                        Change::Ineligible => {
                            inventory.details.as_mut().unwrap()[1].mig_enabled = Some(true);
                        }
                        Change::Eligible => {
                            inventory.details.as_mut().unwrap()[1].mig_enabled = Some(false);
                        }
                        Change::Receipt => {
                            crate::capacity::write_receipt(state, changed)?;
                        }
                        Change::Reordered => inventory.devices.reverse(),
                    }
                    Ok(engine)
                },
            )
            .await;
        if unchanged {
            let (_, mut engine) = result.unwrap();
            // Row order alone is harmless. A new receipt between this
            // check and controller publication must still stop acceptance.
            let pending = engine.pending_pair.take().unwrap();
            drop(pending.check(state).unwrap());
            crate::capacity::write_receipt(state, changed).unwrap();
            assert!(pending.commit(state).is_err());
            engine.stop_owned().await.unwrap();
            continue;
        }
        let Err(error) = result else {
            panic!("published a stale single-card worker");
        };
        assert!(
            error.to_string().contains("changed during startup"),
            "{error}"
        );
    }
}

#[test]
fn cold_pair_stages_single_device_presets_and_preserves_the_split_receipt() {
    let root = tempfile::tempdir().unwrap();
    let (plan, store, reader) = setup(root.path(), budgets(99));
    let original = measure_on(&plan, 262_144);
    let stage = plan.study(&store.load().unwrap().stamp).unwrap();
    assert_eq!(stage.profile().instances, 2);
    assert_ne!(
        stage.profile().backend_revision,
        original.profile.backend_revision
    );
    assert_ne!(stage.keys()[0], stage.keys()[1]);
    reader.0.lock().unwrap().devices.reverse();
    let configs = stage.measure().unwrap();
    assert_ne!(configs[0].working_directory, configs[1].working_directory);
    let mut used = std::collections::BTreeSet::new();
    for (index, config) in configs.iter().enumerate() {
        assert_eq!(config.model_id, "qwen4-abliterated");
        assert!(!config.allow_partial_offload);
        assert_eq!(config.kv_cache, KvCache::F16);
        assert_eq!(
            (config.context_tokens, config.output_tokens),
            (131_072, 16_384)
        );
        assert_eq!(
            config.working_directory.parent().unwrap(),
            plan.state_dir.join("managed-llama")
        );
        assert_eq!(
            config
                .working_directory
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let reading = config.gpu_reading.as_ref().unwrap();
        let id = &stage.layout().copies[index].devices.as_ref().unwrap()[0];
        assert_eq!(reading.facts().used.as_slice(), std::slice::from_ref(id));
        assert_eq!(reading.choice.percent(id), budgets(99).percent(id));
        assert!(used.insert(id.as_str()));
        let (preset, visible, _) = config.staged_on_gpus().unwrap();
        assert_eq!(&visible, id);
        assert!(preset.contains("ctx-size = 131072\npredict = 16384\n"));
        assert!(preset.ends_with("device = CUDA0\nn-gpu-layers = all\nfit = off\n"));
    }
    assert_eq!(used, [FIRST, SECOND].into());
    assert_eq!(
        read_receipt(&plan.state_dir, &original.profile),
        ReceiptLookup::Matched(original.clone())
    );
    assert!(matches!(read_receipt(&plan.state_dir, stage.profile()),
        ReceiptLookup::Stale { receipt, .. } if receipt == original));
}

fn sample(study: &Study) -> ([GpuMemory; 2], Measurements) {
    let fit = std::array::from_fn(|i| GpuMemory {
        device_uuid: study.layout().copies[i].devices.as_ref().unwrap()[0].clone(),
        held: Some(0),
        available: 24_000 * MIB,
        intercept: 18_000 * MIB,
        per_sequence: 32 * MIB,
        kv_per_token: 8192,
        compute_per_token: 0,
        compute_per_sequence_token: 0,
        creep: 32 * MIB,
        kv_cache: KvCache::F16,
    });
    let memory = MemoryBudget::Copies(fit.clone().map(|gpu| vec![gpu]).into());
    let data = Measurements {
        basis: Basis::Measured,
        validated_plan: Some(study.layout().validation_digest(study.profile(), &memory)),
        validated_window: ROOT_WINDOW,
        full_context: None,
        static_rows: false,
        single_decode: 100.,
        baseline_decode: 95.,
        baseline_window: ROOT_WINDOW,
        prefill: 2048.,
        aggregate: [(2, 180.)].into(),
    };
    (fit, data)
}

#[test]
fn replay_requires_the_same_fit_and_rates_for_both_occupancies() {
    let root = tempfile::tempdir().unwrap();
    let (plan, store, _) = setup(root.path(), GpuChoice::All);
    let stage = plan.study(&store.load().unwrap().stamp).unwrap();
    let (fit, data) = sample(&stage);
    let demand = || RootDemand::new(2).at_least(ROOT_WINDOW);
    let (_, checked) = stage.replay(fit.clone(), &data, demand()).unwrap();
    let selected = checked.selection();
    assert_eq!(selected.digests, stage.keys());
    assert_eq!(selected.output, 16_384);
    assert_eq!(selected.candidate.evaluation().domains().count(), 2);
    for d in [
        RootDemand::new(0),
        RootDemand::new(1),
        demand().at_least(262_144),
    ] {
        assert!(stage.replay(fit.clone(), &data, d).is_err());
    }
    let mut swapped = fit.clone();
    swapped.swap(0, 1);
    assert!(stage.replay(swapped, &data, demand()).is_err());
    let mut different = fit.clone();
    different[0].intercept += 1;
    assert!(stage.replay(different, &data, demand()).is_err());
    for change in 0..6 {
        let mut invalid = data.clone();
        match change {
            0 => invalid.validated_plan = None,
            1 => invalid.basis = Basis::Derived,
            2 => invalid.aggregate.clear(),
            3 => invalid.single_decode = 0.,
            4 => invalid.validated_window -= 1,
            _ => invalid.validated_window *= 2,
        }
        assert!(stage.replay(fit.clone(), &invalid, demand()).is_err());
    }
}

#[test]
fn neither_device_can_borrow_free_memory_or_reuse_a_stale_reading() {
    let root = tempfile::tempdir().unwrap();
    let (plan, store, reader) = setup(root.path(), GpuChoice::All);
    let stage = plan.study(&store.load().unwrap().stamp).unwrap();
    let (fit, data) = sample(&stage);
    for change in 0..9 {
        let mut changed = inventory();
        match change {
            0 => changed.free[0].free_mib = Some(16_000),
            1 => changed.free[1].free_mib = None,
            2 => changed.free[1].uuid = SECOND.into(),
            3 => changed.devices[1].uuid = FIRST.into(),
            4 => changed.devices[1].driver = Some("599.99.99".into()),
            5 => changed.details = None,
            6 => changed.details.as_mut().unwrap()[0].index = Some(2),
            7 => changed.apps.push(GpuComputeApp {
                gpu_uuid: FIRST.into(),
                pid: 99,
                used_mib: None,
            }),
            _ => changed.devices[0].compute_capability = Some("8.0".into()),
        }
        *reader.0.lock().unwrap() = changed;
        assert!(stage.measure().is_err(), "change {change}");
        assert!(
            stage
                .replay(fit.clone(), &data, RootDemand::new(2))
                .is_err()
        );
    }
    *reader.0.lock().unwrap() = inventory();
    assert!(stage.measure().is_ok());
    let old = store.load().unwrap();
    let mut changed = old.settings;
    changed.capacity.gpus = budgets(99);
    store.update(&old.stamp, changed).unwrap();
    assert!(stage.measure().is_err());
    assert!(plan.study(&old.stamp).is_err());
}

#[test]
fn health_and_replaced_verified_inputs_disable_a_cold_pair() {
    let root = tempfile::tempdir().unwrap();
    let (plan, store, _) = setup(root.path(), GpuChoice::All);
    let study = plan.study(&store.load().unwrap().stamp).unwrap();
    let mut health = HealthRecord::new("llama.cpp", "qwen4-abliterated", None);
    health.errors = vec![
        CapacityError {
            at_ms: crate::now_ms(),
            kind: CapacityErrorKind::MemoryAdmission,
            prompt_tokens: 65_536,
            ceiling_tokens: ROOT_WINDOW,
        };
        2
    ];
    write_health(&plan.state_dir, &health).unwrap();
    assert!(study.measure().is_err());
    health.errors.clear();
    write_health(&plan.state_dir, &health).unwrap();
    assert!(study.measure().is_ok());
    linux_provision::sparse_installed_fixture(&plan.state_dir.join(ENVIRONMENTS));
    assert!(study.measure().is_err());
    let next = plan.study(&store.load().unwrap().stamp).unwrap();
    let files = plan.weight_files().unwrap();
    assert_eq!(files.len(), 2);
    std::fs::remove_file(&files[0]).unwrap();
    assert!(next.measure().is_err());
}

#[test]
fn a_low_limit_on_either_card_refuses_the_worker() {
    for choice in [budgets(50), GpuChoice::listed([SECOND])] {
        let root = tempfile::tempdir().unwrap();
        let (plan, store, _) = setup(root.path(), choice);
        assert!(
            plan.study(&store.load().unwrap().stamp)
                .and_then(|s| s.measure())
                .is_err()
        );
    }
}

#[tokio::test]
async fn the_two_staged_fixed_workers_match_only_their_own_reviewed_keys() {
    use crate::{capacity::elastic::Layout, engine::llama::tests::linux::launch_fixture_worker};
    let root = tempfile::tempdir().unwrap();
    let (plan, store, _) = setup(root.path(), budgets(99));
    let stage = plan.study(&store.load().unwrap().stamp).unwrap();
    let shape = LinuxLayout::new(1, Layout::Fixed, KvCache::F16).unwrap();
    let split = LinuxLayout::new(2, Layout::Fixed, KvCache::F16).unwrap();
    // The fixture takes an exclusive engine lease per router. Exercise
    // the real staging paths one at a time, without measuring throughput.
    for (index, config) in stage.measure().unwrap().into_iter().enumerate() {
        let work = config.working_directory.clone();
        let stores = Stores::from([(config.model_id.clone(), plan.lease_store().unwrap())]);
        let runtime = private(root.path().join(format!("runtime-{index}")));
        let mut engine = launch_fixture_worker(config, Vec::new(), stores, runtime, shape)
            .await
            .unwrap();
        let matches = engine.matches_primary(shape, &stage.keys()[index]);
        let wrong_key = engine.matches_primary(shape, &stage.keys()[1 - index]);
        let ordinary = engine.matches_primary(LinuxLayout::default(), &stage.keys()[index]);
        let two_slots = engine.matches_primary(split, &stage.keys()[index]);
        let count = engine.fixed_pools().count();
        engine.stop(false).await.unwrap();
        let text = std::fs::read_to_string(work.join("models.ini")).unwrap();
        assert!(
            text.ends_with("device = CUDA0\nn-gpu-layers = all\nfit = off\nkv-unified = false\n")
        );
        assert_eq!(count, 1);
        assert!(matches);
        assert!(!wrong_key && !ordinary && !two_slots);
    }
}

#[test]
fn fixed_load_floor_includes_growth_and_excludes_foreign_allocations() {
    let root = tempfile::tempdir().unwrap();
    let (plan, store, reader) = setup(root.path(), GpuChoice::All);
    let study = plan.study(&store.load().unwrap().stamp).unwrap();
    let [mut first, _] = study.measure().unwrap();
    let required = first.independent_minimum_mib(&study.keys()[0]).unwrap();
    assert!(first.independent_minimum_mib(&study.keys()[1]).is_err());
    let mut changed = inventory();
    for device in &mut changed.free {
        device.free_mib = Some(required);
    }
    *reader.0.lock().unwrap() = changed;
    assert!(study.measure().is_ok());
    reader.0.lock().unwrap().free[0].free_mib = Some(required - 1);
    assert!(study.measure().is_err());
    first.output_tokens -= 1;
    assert!(first.independent_minimum_mib(&study.keys()[0]).is_err());
}

#[test]
fn automatic_study_never_replaces_an_explicit_setting() {
    for change in 0..5 {
        let root = tempfile::tempdir().unwrap();
        let (mut plan, store, _) = setup(root.path(), GpuChoice::All);
        let old = store.load().unwrap();
        let mut settings = old.settings;
        let ExecutionSettings::ManagedLlamaCpp(m) = &mut settings.execution else {
            unreachable!()
        };
        match change {
            0 => m.context_tokens = Some(262_144),
            1 => m.output_tokens = Some(8192),
            2 => m.max_active_runs = 1,
            3 => m.allow_unqualified_gpu = true,
            _ => settings.capacity.allow_partial_offload = true,
        }
        plan.managed = m.clone();
        let current = store.update(&old.stamp, settings).unwrap();
        plan.settings = current.settings;
        assert!(plan.study(&current.stamp).is_err(), "change {change}");
    }
}

#[test]
fn exact_128k_setting_constrains_each_independent_worker_without_rewriting_settings() {
    use crate::capacity::elastic::CapacityPins;
    let root = tempfile::tempdir().unwrap();
    let (mut plan, store, _) = setup(root.path(), GpuChoice::All);
    let old = store.load().unwrap();
    let mut settings = old.settings;
    let ExecutionSettings::ManagedLlamaCpp(m) = &mut settings.execution else {
        unreachable!()
    };
    m.context_tokens = Some(ROOT_WINDOW as u32);
    plan.managed = m.clone();
    let current = store.update(&old.stamp, settings).unwrap();
    plan.settings = current.settings;
    let study = plan.study(&current.stamp).unwrap();
    let (fit, data) = sample(&study);
    let two = RootDemand::new(2).at_least(ROOT_WINDOW);
    let (configs, checked) = study.replay(fit.clone(), &data, two).unwrap();
    let CapacityPins::Plan(pinned) = checked.selection().pins else {
        unreachable!()
    };
    assert_eq!(pinned.copies.len(), 2);
    for (config, pin) in configs.iter().zip(&pinned.copies) {
        assert_eq!(pin.pool_tokens, Some(ROOT_WINDOW));
        assert_eq!(u64::from(config.context_tokens), ROOT_WINDOW);
    }
    assert!(
        study
            .replay(fit, &data, two.at_least(2 * ROOT_WINDOW))
            .is_err()
    );
    assert_eq!(store.load().unwrap().stamp, current.stamp);
    let CapacityPins::Plan(ordinary) = plan.settings.capacity_plan() else {
        unreachable!()
    };
    assert_eq!(ordinary.copies, pinned.copies[..1]);
}
