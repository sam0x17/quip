//! Exercise the real primary/companion staging path with fake devices and
//! an isolated, independently supplied replay digest.

use super::*;
use crate::{
    capacity::{
        ReceiptLookup,
        elastic::{
            Layout,
            pair_check::{Launch, tests::install_fixture},
        },
        host::PlatformFacts,
        read_receipt,
    },
    engine::{controller::EngineRoutes, llama::tests::linux::launch_fixture_worker},
    execution::GenerationCapacity,
};

const PRIMARY: &str = "qwen4-abliterated";
const OTHER: &str = "qwen4-standard";

fn fixture(root: &Path) -> (ManagedLlamaPlan, RuntimePaths) {
    let (plan, _) = two_gpu_plan(root, two_rtx_4090s());
    let mut host = (plan.host)();
    let PlatformFacts::Linux(linux) = &mut host.platform else {
        unreachable!()
    };
    linux.cpu = Some("fixture cpu".into());
    let paths = RuntimePaths::new(&plan.state_dir, &plan.config_dir).unwrap();
    linux_provision::sparse_installed_fixture(&paths.state.join(ENVIRONMENTS));
    (plan.with_host(Arc::new(move || host.clone())), paths)
}

fn reviewed(plan: &ManagedLlamaPlan) -> String {
    let gpus = plan.read_gpus_now();
    let (capacity, _, resolution) = plan.resolve_launch(&plan.state_dir, plan.tier, &gpus);
    let (target, earlier) = resolution.unwrap();
    let launch = Launch::new(
        &gpus.host,
        gpus.reading.as_deref().unwrap(),
        &target,
        &earlier,
        LinuxLayout::new(2, Layout::Fixed, KvCache::F16).unwrap(),
        plan.launch_limits(&capacity).1,
    )
    .unwrap();
    install_fixture(&plan.state_dir, launch)
}

#[tokio::test]
async fn replacement_rechecks_the_pair_and_preserves_the_ordinary_measurement() {
    let root = tempfile::tempdir().unwrap();
    let (mut plan, paths) = fixture(root.path());
    let single = measure_on(&plan, 262_144);
    let digest = reviewed(&plan);
    let mut previous = None;
    // A candidate file by itself and a different review both stay single.
    // On replacement remove the review while the probe remains valid.
    for (generation, approved) in [
        None,
        Some("different"),
        Some(digest.as_str()),
        Some(digest.as_str()),
        None,
    ]
    .into_iter()
    .enumerate()
    {
        let paired = matches!(generation, 2 | 3);
        plan.reviewed_pair = approved.map(str::to_owned);
        if generation == 3 {
            let directory = plan
                .settings
                .model_storage
                .destination(&paths.config, OTHER)
                .unwrap();
            llama_weights::sparse_verified_fixture(&paths.config, OTHER, &directory);
        }
        let runtime = private(root.path().join(format!("runtime-{generation}")));
        let mut work = PathBuf::new();
        let (mut config, mut engine) = plan
            .start_with(
                &paths,
                false,
                previous.as_ref(),
                None,
                |first, others, stores, worker| {
                    work = first.working_directory.clone();
                    assert_eq!(
                        (first.context_tokens, first.output_tokens),
                        (262_144, 32_768)
                    );
                    assert_eq!(first.kv_cache, KvCache::F16);
                    assert_eq!(worker.sequences(), if paired { 2 } else { 1 });
                    launch_fixture_worker(first, others, stores, runtime, worker)
                },
            )
            .await
            .unwrap();
        previous = engine.launched_on.clone();
        let review = previous.as_ref().unwrap().reviewed.as_ref();
        assert_eq!(review.is_some(), paired);
        if let Some(review) = review {
            assert_eq!(review.digest, digest);
            assert_ne!(review.profile, single.profile.digest());
        }
        assert_eq!(
            previous.as_ref().unwrap().profile,
            Some(single.profile.digest())
        );
        assert_eq!(
            config.launched.as_ref().unwrap().receipt_digest,
            Some(single.digest())
        );
        let active = config.launched.as_ref().unwrap();
        assert_eq!(active.worker.is_some(), paired);
        if let Some(worker) = &active.worker {
            assert_eq!(worker.sequences, 2);
            assert_eq!(worker.layout, Layout::Fixed);
            assert_eq!(worker.pool_tokens, active.context_tokens * 2);
            assert!(worker.allocation_digest.is_none());
        }
        assert!(active.models.iter().all(|other| other.worker.is_none()));
        if generation == 3 {
            let next = plan.replacing(PRIMARY, Some(OTHER)).unwrap().unwrap();
            assert!(next.reviewed_pair.is_none());
            let mut rollback = previous.clone().unwrap();
            let selection = rollback.used.clone();
            let (profile, limit) = &engine.profiles[OTHER];
            rollback.replace_primary(profile, *limit);
            assert!(rollback.reviewed.is_none());
            assert_eq!(rollback.used, selection);
            assert_eq!(&rollback.profile, profile);
        }
        let args = std::fs::read_to_string(work.join("router-args")).unwrap();
        assert_eq!(args.contains("--parallel"), !paired);
        assert_eq!(args.contains("--cache-ram"), !paired);
        assert!(args.contains("--offline") && args.contains("--no-models-autoload"));
        let text = std::fs::read_to_string(work.join("models.ini")).unwrap();
        let selected = text.split(&format!("[{OTHER}]")).next().unwrap();
        assert!(selected.contains("tensor-split = 20,22\n"));
        if paired {
            assert!(selected.contains("ctx-size = 524288\npredict = 32768\n"));
            assert!(selected.ends_with("parallel = 2\ncache-ram = 0\nkv-unified = false\nctx-checkpoints = 8\nslot-prompt-similarity = 0\nbatch-size = 2048\n"));
        } else {
            assert!(selected.contains("ctx-size = 262144\npredict = 32768\n"));
            assert!(!text.contains("parallel = "));
        }
        assert!(!text.contains("cache-type-"));
        if generation >= 3 {
            let other = text.split_once(&format!("[{OTHER}]")).unwrap().1;
            assert!(other.contains("ctx-size = 262144\npredict = 32768\n"));
            assert_eq!(other.ends_with("parallel = 1\ncache-ram = 0\n"), paired);
        }
        assert_eq!(engine.fixed_pools().count(), usize::from(paired));
        let capacity = Arc::new(GenerationCapacity::new(&config));
        let routes =
            EngineRoutes::launched(config.managed_inference.take().unwrap(), capacity.clone());
        let rows = routes.local_models();
        assert_eq!(rows.len(), if generation >= 3 { 2 } else { 1 });
        for row in rows.iter() {
            assert_eq!(capacity.of(&row.id).0.limit, 262_144);
            assert_eq!((row.context_tokens, row.output_tokens), (262_144, 32_768));
            let session = quip_types::SessionId::new();
            let route = routes
                .route_model(session, None, false, &row.id, None)
                .await
                .unwrap();
            assert_eq!(route.context_limit, Some(262_144));
            assert_eq!(route.context_tokens, Some(262_144));
            assert_eq!(
                route.gate.unwrap().pool().is_some(),
                paired && row.id == PRIMARY
            );
        }
        drop(routes);
        engine.stop(false).await.unwrap();
    }
    assert_eq!(
        read_receipt(&paths.state, &single.profile),
        ReceiptLookup::Matched(single)
    );
}

#[tokio::test]
async fn a_changed_base_receipt_does_not_inherit_the_unprobed_pair() {
    let root = tempfile::tempdir().unwrap();
    let (mut plan, paths) = fixture(root.path());
    plan.reviewed_pair = Some(reviewed(&plan));
    let receipt = measure_on(&plan, 262_144);
    let runtime = private(root.path().join("runtime"));
    let (config, mut engine) = plan
        .start_with(
            &paths,
            false,
            None,
            None,
            |first, others, stores, worker| {
                assert_eq!(worker, LinuxLayout::default());
                launch_fixture_worker(first, others, stores, runtime, worker)
            },
        )
        .await
        .unwrap();
    assert_eq!(
        config.launched.unwrap().receipt_digest,
        Some(receipt.digest())
    );
    assert_eq!(engine.fixed_pools().count(), 0);
    engine.stop(false).await.unwrap();
}

#[tokio::test]
async fn a_failed_start_keeps_the_review_and_probe_available_for_recovery() {
    let root = tempfile::tempdir().unwrap();
    let (mut plan, paths) = fixture(root.path());
    let receipt = measure_on(&plan, 262_144);
    plan.reviewed_pair = Some(reviewed(&plan));
    let failure = plan
        .start_with(
            &paths,
            false,
            None,
            None,
            |first, others, stores, worker| {
                assert_eq!(worker.sequences(), 2);
                // A missing store lease must fail before a process can start.
                assert!(others.is_empty());
                let runtime = private(root.path().join("rejected"));
                drop(stores);
                launch_fixture_worker(first, others, Default::default(), runtime, worker)
            },
        )
        .await;
    assert!(failure.is_err());
    assert_eq!(
        read_receipt(&paths.state, &receipt.profile),
        ReceiptLookup::Matched(receipt)
    );
    let runtime = private(root.path().join("recovery"));
    let (_, mut engine) = plan
        .start_with(
            &paths,
            false,
            None,
            None,
            |first, others, stores, worker| {
                assert_eq!(worker.sequences(), 2);
                launch_fixture_worker(first, others, stores, runtime, worker)
            },
        )
        .await
        .unwrap();
    assert_eq!(engine.fixed_pools().count(), 1);
    engine.stop(false).await.unwrap();
}

#[tokio::test]
async fn a_shared_launch_keeps_the_measured_default_and_exposes_the_larger_pin() {
    let root = tempfile::tempdir().unwrap();
    let (plan, paths) = fixture(root.path());
    let mut plan = plan.with_cold_pair();
    plan.managed.context_tokens = Some(491_520);
    let receipt = measure_on(&plan, 131_072);
    let runtime = private(root.path().join("runtime"));
    let (mut config, mut engine) = plan
        .start_with(
            &paths,
            false,
            None,
            None,
            |first, others, stores, worker| {
                assert_eq!(first.context_tokens, 131_072);
                assert_eq!(first.output_tokens, 32_768);
                assert!(worker.usable_pool().unwrap() > 491_520);
                launch_fixture_worker(first, others, stores, runtime, worker)
            },
        )
        .await
        .unwrap();
    let capacity = Arc::new(GenerationCapacity::new(&config));
    let routes = EngineRoutes::launched(config.managed_inference.take().unwrap(), capacity);
    for requested in [None, Some(491_520)] {
        let route = routes
            .route_model(
                quip_types::SessionId::new(),
                None,
                false,
                PRIMARY,
                requested,
            )
            .await
            .unwrap();
        assert_eq!(route.context_limit, Some(491_520));
        assert_eq!(route.context_tokens, requested.or(Some(131_072)));
        assert!(route.gate.unwrap().pool().is_some());
    }
    drop(routes);
    engine.stop(false).await.unwrap();
    assert_eq!(
        read_receipt(&paths.state, &receipt.profile),
        ReceiptLookup::Matched(receipt)
    );
}

#[tokio::test]
async fn pinning_the_pool_to_one_window_prevents_a_pair_after_a_restart() {
    let root = tempfile::tempdir().unwrap();
    let (mut plan, paths) = fixture(root.path());
    let receipt = measure_on(&plan, 262_144);
    plan.reviewed_pair = Some(reviewed(&plan));
    let mut previous = None;
    for (index, pinned) in [false, true, true, false].into_iter().enumerate() {
        plan.managed.context_tokens = pinned.then_some(262_144);
        let runtime = private(root.path().join(format!("runtime-{index}")));
        let mut work = PathBuf::new();
        let (mut config, mut engine) = plan
            .start_with(
                &paths,
                false,
                if index == 2 { None } else { previous.as_ref() },
                None,
                |first, others, stores, worker| {
                    work = first.working_directory.clone();
                    assert_eq!(worker.sequences(), if pinned { 1 } else { 2 });
                    launch_fixture_worker(first, others, stores, runtime, worker)
                },
            )
            .await
            .unwrap();
        let text = std::fs::read_to_string(work.join("models.ini")).unwrap();
        assert_eq!(text.contains("ctx-size = 262144\n"), pinned);
        assert_eq!(text.contains("ctx-size = 524288\n"), !pinned);
        let capacity = Arc::new(GenerationCapacity::new(&config));
        let routes = EngineRoutes::launched(config.managed_inference.take().unwrap(), capacity);
        let route = routes
            .route_model(quip_types::SessionId::new(), None, false, PRIMARY, None)
            .await
            .unwrap();
        assert_eq!(route.context_limit, Some(262_144));
        assert_eq!(route.gate.unwrap().pool().is_some(), !pinned);
        previous = engine.launched_on.clone();
        drop(routes);
        engine.stop(false).await.unwrap();
    }
    assert_eq!(
        read_receipt(&paths.state, &receipt.profile),
        ReceiptLookup::Matched(receipt)
    );
}

#[tokio::test]
async fn a_rejected_pair_is_reaped_before_one_automatic_ordinary_launch() {
    for fail_ordinary in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (mut plan, paths) = fixture(root.path());
        let receipt = measure_on(&plan, 262_144);
        // Recoverable from the validation set, but must stay absent until
        // a usable route has been constructed.
        std::fs::remove_file(crate::capacity::receipt_path(
            &paths.state,
            &receipt.profile,
        ))
        .unwrap();
        let (_, saved, _) = plan.resolve_launch(&paths.state, plan.tier, &plan.read_gpus_now());
        let prior = saved.unwrap().receipt_digest.unwrap();
        plan.reviewed_pair = Some(reviewed(&plan));
        let rejected = std::sync::atomic::AtomicU32::new(0);
        let mut attempts = vec![];
        let result = plan
            .start_recovering(
                &paths,
                false,
                None,
                None,
                |first, others, stores, worker| {
                    let pair = attempts.is_empty();
                    attempts.push(worker.sequences());
                    assert!(attempts.len() <= 2);
                    assert_eq!(first.context_tokens, 262_144);
                    assert_eq!(first.output_tokens, 32_768);
                    assert_eq!(next_receipt(&plan), ReceiptLookup::Missing);
                    let pid = &rejected;
                    if !pair {
                        let prior = pid.load(std::sync::atomic::Ordering::Acquire);
                        assert_ne!(prior, 0);
                        assert!(!Path::new(&format!("/proc/{prior}")).exists());
                    }
                    let runtime =
                        private(root.path().join(if pair { "wrong" } else { "ordinary" }));
                    async move {
                        if !pair && fail_ordinary {
                            return Err(LlamaError::Invalid("ordinary launch failed"));
                        }
                        let engine = launch_fixture_worker(
                            first,
                            others,
                            stores,
                            runtime,
                            LinuxLayout::default(),
                        )
                        .await?;
                        if pair {
                            pid.store(engine.pid(), std::sync::atomic::Ordering::Release);
                        }
                        Ok(engine)
                    }
                },
            )
            .await;
        assert_eq!(attempts, [2, 1]);
        if fail_ordinary {
            assert!(
                result
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("ordinary launch failed")
            );
            assert_eq!(next_receipt(&plan), ReceiptLookup::Missing);
        } else {
            let (mut config, mut engine) = result.unwrap();
            assert!(engine.launched_on.as_ref().unwrap().reviewed.is_none());
            assert_eq!(engine.fixed_pools().count(), 0);
            // The controller still owns the final decision after route
            // assembly. Simulate that step here under its writer guard.
            assert_eq!(next_receipt(&plan), ReceiptLookup::Missing);
            let pending = engine.pending_pair.take().unwrap();
            let guard = pending.commit(&paths.state).unwrap();
            let ReceiptLookup::Matched(restored) = next_receipt(&plan) else {
                panic!("missing ordinary receipt")
            };
            assert_eq!(restored.digest(), prior);
            assert_eq!(
                config.launched.as_ref().unwrap().receipt_digest.as_ref(),
                Some(&prior)
            );
            let capacity = Arc::new(GenerationCapacity::new(&config));
            let routes = EngineRoutes::launched(config.managed_inference.take().unwrap(), capacity);
            drop(guard);
            let route = routes
                .route_model(quip_types::SessionId::new(), None, false, PRIMARY, None)
                .await
                .unwrap();
            assert_eq!(route.context_limit, Some(262_144));
            assert!(route.gate.unwrap().pool().is_none());
            drop(routes);
            engine.stop(false).await.unwrap();
        }
    }
}

#[tokio::test]
async fn withdrawing_the_review_during_start_restores_only_the_unchanged_ordinary_profile() {
    for change_capacity in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (mut plan, paths) = fixture(root.path());
        measure_on(&plan, 262_144);
        plan.reviewed_pair = Some(reviewed(&plan));
        let mut attempts = Vec::new();
        let result = plan
            .start_recovering(
                &paths,
                false,
                None,
                None,
                |first, others, stores, worker| {
                    let is_pair = attempts.is_empty();
                    attempts.push(worker.sequences());
                    let runtime =
                        private(
                            root.path()
                                .join(if is_pair { "paired" } else { "ordinary" }),
                        );
                    let plan = &plan;
                    async move {
                        let engine =
                            launch_fixture_worker(first, others, stores, runtime, worker).await?;
                        if is_pair {
                            let stem = crate::capacity::profile_file_stem("llama.cpp", PRIMARY);
                            let active =
                                plan.state_dir.join(format!("capacity/pair-{stem}-0.json"));
                            std::fs::remove_file(active)?;
                            if change_capacity {
                                measure_on(plan, 131_072);
                            }
                        }
                        Ok(engine)
                    }
                },
            )
            .await;
        if change_capacity {
            // Do not start an unverified smaller replacement or overwrite a fresh receipt.
            assert_eq!(attempts, [2]);
            assert!(result.is_err());
            assert!(
                matches!(next_receipt(&plan), ReceiptLookup::Matched(r) if r.context_tokens==131_072)
            );
        } else {
            assert_eq!(attempts, [2, 1]);
            let (config, mut engine) = result.unwrap();
            assert_eq!(config.capacity.limit, 262_144);
            assert_eq!(engine.fixed_pools().count(), 0);
            assert!(engine.launched_on.as_ref().unwrap().reviewed.is_none());
            engine.stop(false).await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_fresh_ordinary_measurement_alone_wins_during_either_launch() {
    for (change_on, window) in [(2, 131_072), (1, 131_072), (2, 262_144), (1, 262_144)] {
        let root = tempfile::tempdir().unwrap();
        let (mut plan, paths) = fixture(root.path());
        let measured = measure_on(&plan, 262_144);
        std::fs::remove_file(crate::capacity::receipt_path(
            &paths.state,
            &measured.profile,
        ))
        .unwrap();
        plan.reviewed_pair = Some(reviewed(&plan));
        let mut attempts = vec![];
        let replacement = crate::capacity::CapacityReceipt::new(
            measured.profile.clone(),
            window,
            MEASURED_AT + 1,
            "later probe",
        );
        let run = plan
            .start_recovering(
                &paths,
                false,
                None,
                None,
                |first, others, stores, worker| {
                    let count = worker.sequences();
                    attempts.push(count);
                    let runtime = private(root.path().join(format!("attempt-{}", attempts.len())));
                    let plan = &plan;
                    let replacement = &replacement;
                    async move {
                        // If testing fallback, first fail the checked layout alone.
                        let layout = if change_on == 1 {
                            LinuxLayout::default()
                        } else {
                            worker
                        };
                        let engine =
                            launch_fixture_worker(first, others, stores, runtime, layout).await?;
                        if count == change_on {
                            // Leave the approval intact. A receipt replacement alone
                            // must suffice to invalidate an in-progress launch.
                            crate::capacity::write_receipt(&plan.state_dir, replacement).unwrap();
                        }
                        Ok(engine)
                    }
                },
            )
            .await;
        assert!(
            next_receipt(&plan) == ReceiptLookup::Matched(replacement),
            "overwrote a newer receipt on the {change_on}-slot start"
        );
        assert!(run.is_err());
        if change_on == 2 {
            assert_eq!(attempts, [2]);
        } else {
            assert_eq!(attempts, [2, 1]);
        }
    }
}

#[tokio::test]
async fn the_retry_verifies_the_staged_ordinary_worker_before_restoring_anything() {
    for change in ["window", "output", "backend", "slots", "cache", "devices"] {
        let root = tempfile::tempdir().unwrap();
        let (mut plan, paths) = fixture(root.path());
        let measured = measure_on(&plan, 262_144);
        std::fs::remove_file(crate::capacity::receipt_path(
            &paths.state,
            &measured.profile,
        ))
        .unwrap();
        plan.reviewed_pair = Some(reviewed(&plan));
        let mut attempts = vec![];
        let last = std::sync::atomic::AtomicU32::new(0);
        let run = plan
            .start_recovering(
                &paths,
                false,
                None,
                None,
                |mut first, others, stores, worker| {
                    attempts.push(worker.sequences());
                    let runtime = private(root.path().join(format!("attempt-{}", attempts.len())));
                    let mut layout = LinuxLayout::default();
                    if worker.sequences() == 1 {
                        match change {
                            "window" => first.context_tokens /= 2,
                            "output" => first.output_tokens /= 2,
                            "backend" => first.backend.push_str("-changed"),
                            "slots" => {
                                layout = LinuxLayout::new(2, Layout::Fixed, KvCache::F16).unwrap()
                            }
                            "cache" => {
                                layout = LinuxLayout::new(2, Layout::Fixed, KvCache::Q8).unwrap()
                            }
                            "devices" => Arc::make_mut(first.gpu_reading.as_mut().unwrap())
                                .selection
                                .used
                                .reverse(),
                            _ => unreachable!(),
                        }
                    }
                    let last = &last;
                    async move {
                        let engine = launch_fixture_worker(first, others, stores, runtime, layout)
                            .await
                            .unwrap();
                        last.store(engine.pid(), std::sync::atomic::Ordering::Release);
                        Ok(engine)
                    }
                },
            )
            .await;
        assert_eq!(attempts, [2, 1]);
        let Err(error) = run else {
            panic!("published an ordinary worker with changed {change}")
        };
        assert!(
            error.to_string().contains("ordinary worker changed"),
            "{change}: {error}"
        );
        let pid = last.load(std::sync::atomic::Ordering::Acquire);
        assert_ne!(pid, 0);
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        assert_eq!(next_receipt(&plan), ReceiptLookup::Missing);
    }
}

#[tokio::test]
async fn a_fixed_pool_must_match_the_reviewed_primary_after_staging() {
    type Change = fn(&mut LlamaConfig, &mut LinuxLayout);
    let changes: [(&str, Change); 7] = [
        ("extra slot", |_, worker| {
            *worker = LinuxLayout::new(3, Layout::Fixed, KvCache::F16).unwrap();
        }),
        ("different cache", |_, worker| {
            *worker = LinuxLayout::new(2, Layout::Fixed, KvCache::Q8).unwrap();
        }),
        ("smaller window", |model, _| model.context_tokens /= 2),
        ("smaller output", |model, _| model.output_tokens /= 2),
        ("different backend", |model, _| {
            model.backend.push_str("-other")
        }),
        ("substituted projector", |model, _| {
            let projector = model.projector.as_mut().unwrap();
            *projector = projector.with_file_name("other.gguf");
            std::fs::write(projector, []).unwrap();
        }),
        ("reversed GPUs", |model, _| {
            Arc::make_mut(model.gpu_reading.as_mut().unwrap())
                .selection
                .used
                .reverse();
        }),
    ];
    for (name, change) in changes {
        let root = tempfile::tempdir().unwrap();
        let (mut plan, paths) = fixture(root.path());
        let receipt = measure_on(&plan, 262_144);
        plan.reviewed_pair = Some(reviewed(&plan));
        let runtime = private(root.path().join("wrong"));
        let result = plan
            .start_with(
                &paths,
                false,
                None,
                None,
                |mut first, others, stores, mut worker| {
                    assert_eq!(
                        worker,
                        LinuxLayout::new(2, Layout::Fixed, KvCache::F16).unwrap()
                    );
                    change(&mut first, &mut worker);
                    async move {
                        let engine = launch_fixture_worker(first, others, stores, runtime, worker)
                            .await
                            .unwrap();
                        // This is a valid router with exactly one primary fixed pool.
                        // The publication check must catch the changed settings.
                        assert_eq!(engine.fixed_pools().count(), 1);
                        Ok(engine)
                    }
                },
            )
            .await;
        let Err(error) = result else {
            panic!("published a changed worker for {name}");
        };
        assert!(
            error.to_string().contains("staged worker changed"),
            "{name}: {error}"
        );
        assert_eq!(
            read_receipt(&paths.state, &receipt.profile),
            ReceiptLookup::Matched(receipt)
        );
    }
}

#[tokio::test]
async fn changed_host_or_companion_prevents_both_launches_from_publishing_old_measurements() {
    for (change_on, host_changed) in [(2, true), (1, true), (2, false), (1, false)] {
        let root = tempfile::tempdir().unwrap();
        let (mut plan, paths) = fixture(root.path());
        let directory = plan
            .settings
            .model_storage
            .destination(&paths.config, OTHER)
            .unwrap();
        llama_weights::sparse_verified_fixture(&paths.config, OTHER, &directory);
        let other = plan.replacing(PRIMARY, Some(OTHER)).unwrap().unwrap();
        let prior = measure_on(&other, 262_144);
        let changed = crate::capacity::CapacityReceipt::new(
            prior.profile.clone(),
            131_072,
            MEASURED_AT + 1,
            "changed companion",
        );
        let first = measure_on(&plan, 262_144);
        for r in [&prior, &first] {
            std::fs::remove_file(crate::capacity::receipt_path(&paths.state, &r.profile)).unwrap();
        }
        let facts = plan.host.clone();
        let switch = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = switch.clone();
        plan = plan.with_host(Arc::new(move || {
            let mut host = facts();
            if flag.load(std::sync::atomic::Ordering::Acquire) {
                let PlatformFacts::Linux(linux) = &mut host.platform else {
                    unreachable!()
                };
                linux.driver = Some("610.00.00".into());
            }
            host
        }));
        plan.reviewed_pair = Some(reviewed(&plan));
        let mut attempts = vec![];
        let run = plan
            .start_recovering(
                &paths,
                false,
                None,
                None,
                |first, others, stores, worker| {
                    assert_eq!(others.len(), 1);
                    let count = worker.sequences();
                    attempts.push(count);
                    let runtime = private(root.path().join(format!("attempt-{}", attempts.len())));
                    let switch = switch.clone();
                    let changed = &changed;
                    let state = &paths.state;
                    async move {
                        let layout = if change_on == 1 {
                            LinuxLayout::default()
                        } else {
                            worker
                        };
                        let engine =
                            launch_fixture_worker(first, others, stores, runtime, layout).await?;
                        if count == change_on {
                            if host_changed {
                                switch.store(true, std::sync::atomic::Ordering::Release);
                            } else {
                                crate::capacity::write_receipt(state, changed)?;
                            }
                        }
                        Ok(engine)
                    }
                },
            )
            .await;
        assert!(run.is_err());
        assert_eq!(attempts.len(), if change_on == 2 { 1 } else { 2 });
        assert_eq!(
            read_receipt(&paths.state, &first.profile),
            ReceiptLookup::Missing
        );
        assert_eq!(
            read_receipt(&paths.state, &prior.profile),
            if host_changed {
                ReceiptLookup::Missing
            } else {
                ReceiptLookup::Matched(changed)
            }
        );
    }
}

#[tokio::test]
async fn a_failed_pair_runs_one_slot_until_a_fresh_review_at_a_safe_boundary() {
    failed_pair(false).await;
}

#[tokio::test]
async fn a_pinned_restore_keeps_the_solo_deadline_and_rechecks_at_expiry() {
    failed_pair(true).await;
}

async fn failed_pair(pinned: bool) {
    let served = [PRIMARY.to_owned()];
    let root = tempfile::tempdir().unwrap();
    let (mut plan, paths) = fixture(root.path());
    let receipt = measure_on(&plan, 262_144);
    plan.reviewed_pair = Some(reviewed(&plan));
    let mut snapshot = None;
    let mut last = None;
    // A second failure backs off again. Loss of the record while
    // waiting ends automatic attempts, even after the timer expires.
    for (index, slots) in [2, 1, 1, 2, 1, 1].into_iter().enumerate() {
        if index == 3 || index == 5 {
            let previous: &mut LaunchedGpus = snapshot.as_mut().unwrap();
            let Some(Recovery::Single { retry_at, .. }) = previous.recovery.as_deref_mut() else {
                panic!()
            };
            *retry_at = Some(tokio::time::Instant::now());
        }
        if pinned && index == 3 {
            // Restoration has no earlier worker to roll back to. Even after
            // expiry, restore the known solo layout first and leave the
            // pair retry due for the ordinary inventory transition.
            let runtime = private(root.path().join("expired-restore"));
            let prior = snapshot.as_ref().unwrap().retry_at().unwrap();
            let (config, mut engine) = plan
                .start_with(
                    &paths,
                    false,
                    snapshot.as_ref(),
                    Some(&served),
                    |first, others, stores, layout| {
                        assert_eq!(layout.sequences(), 1);
                        launch_fixture_worker(first, others, stores, runtime, layout)
                    },
                )
                .await
                .unwrap();
            snapshot = engine.launched_on.clone();
            let current = snapshot.as_mut().unwrap();
            current.published(tokio::time::Instant::now());
            assert_eq!(current.retry_at(), Some(prior));
            drop(config);
            engine.stop(false).await.unwrap();
        }
        if index == 5 {
            let stem = crate::capacity::profile_file_stem("llama.cpp", PRIMARY);
            std::fs::remove_file(paths.state.join(format!("capacity/pair-{stem}-0.json"))).unwrap();
        }
        let runtime = private(root.path().join(format!("reload-{index}")));
        let (config, mut engine) = plan
            .start_with(
                &paths,
                false,
                snapshot.as_ref(),
                (pinned && index == 2).then_some(served.as_slice()),
                |first, others, stores, layout| {
                    assert_eq!(layout.sequences(), slots);
                    assert_eq!(
                        (first.context_tokens, first.output_tokens),
                        (262_144, 32_768)
                    );
                    launch_fixture_worker(first, others, stores, runtime, layout)
                },
            )
            .await
            .unwrap();
        assert_eq!(config.capacity.limit, 262_144);
        let previous = snapshot.as_ref().and_then(LaunchedGpus::retry_at);
        snapshot = engine.launched_on.clone();
        let current = snapshot.as_mut().unwrap();
        let published = tokio::time::Instant::now();
        current.published(published);
        assert_eq!(current.reviewed.is_some(), slots == 2);
        match current.recovery.as_deref() {
            Some(Recovery::Parallel { failed, .. }) => {
                assert!(!failed.load(std::sync::atomic::Ordering::Acquire));
                if let Some(old) = last.as_ref() {
                    assert!(!Arc::ptr_eq(failed, old));
                }
                last = Some(failed.clone());
                if index == 0 {
                    // Reapprove identical evidence on disk after staging. Only the
                    // new generation may use the new approval for a cold load.
                    let stem = crate::capacity::profile_file_stem("llama.cpp", PRIMARY);
                    std::fs::remove_file(paths.state.join(format!("capacity/pair-{stem}-0.json")))
                        .unwrap();
                    assert_eq!(Some(reviewed(&plan)), plan.reviewed_pair);
                    let gate = engine.gate();
                    let _lease = gate.acquire().unwrap();
                    assert!(
                        gate.check_dispatch()
                            .await
                            .unwrap_err()
                            .contains("approval")
                    );
                } else {
                    engine.fixed_pools().next().unwrap().reject_for_test();
                }
                assert!(failed.load(std::sync::atomic::Ordering::Acquire));
                assert!(config.managed_inference.as_ref().unwrap().retiring_fixed());
            }
            Some(Recovery::Single { retry_at, backoff }) => {
                let expected = if index == 4 { 60 } else { 30 };
                assert_eq!(*backoff, std::time::Duration::from_secs(expected));
                if index == 2 {
                    assert_eq!(*retry_at, previous);
                } else {
                    assert_eq!(*retry_at, Some(published + *backoff));
                }
                assert!(current.retry_at().unwrap() > tokio::time::Instant::now());
            }
            None => assert_eq!(index, 5),
        }
        drop(config);
        engine.stop(false).await.unwrap();
    }
    assert_eq!(next_receipt(&plan), ReceiptLookup::Matched(receipt));
}

#[tokio::test]
async fn interrupted_inventory_restores_all_aliases_before_a_restarted_worker_can_run() {
    use crate::{
        capacity::{read_applied, receipt_path},
        engine::controller::{EngineController, EnginePlan},
    };
    use quip_types::{
        EngineCommand,
        fault::{Action, Errno, FaultPlan},
    };
    use std::sync::Mutex;

    let root = tempfile::tempdir().unwrap();
    let (mut plan, paths) = fixture(root.path());
    let directory = plan
        .settings
        .model_storage
        .destination(&paths.config, OTHER)
        .unwrap();
    llama_weights::sparse_verified_fixture(&paths.config, OTHER, &directory);
    let other = plan.replacing(PRIMARY, Some(OTHER)).unwrap().unwrap();
    let receipts = [measure_on(&plan, 262_144), measure_on(&other, 262_144)];
    let dir = paths.state.join("capacity");
    let history = |id: &str| dir.join(format!("llama.cpp-{id}.validations.json"));
    let paths_before = [history(PRIMARY), history(OTHER)];
    let histories = paths_before
        .each_ref()
        .map(|path| std::fs::read(path).unwrap());
    let current = receipts
        .each_ref()
        .map(|r| receipt_path(&paths.state, &r.profile));
    for path in &current {
        std::fs::remove_file(path).unwrap();
    }
    plan.reviewed_pair = Some(reviewed(&plan));

    let children = Arc::new(Mutex::new(Vec::new()));
    plan.launch = Some(Arc::new({
        let root = root.path().to_owned();
        let children = children.clone();
        let current = current.clone();
        let paths_before = paths_before.clone();
        let histories = histories.clone();
        move |first, others, stores, layout| {
            assert_eq!(layout.sequences(), 2);
            assert_eq!(others.len(), 1);
            assert!(current.iter().all(|path| !path.exists()));
            assert_eq!(
                paths_before.each_ref().map(|p| std::fs::read(p).unwrap()),
                histories
            );
            let work = private(root.join(format!("worker-{}", children.lock().unwrap().len())));
            let children = children.clone();
            Box::pin(async move {
                let worker = launch_fixture_worker(first, others, stores, work, layout).await?;
                children.lock().unwrap().push(worker.pid());
                Ok(worker)
            })
        }
    }));

    // The router starts, but accepting its evidence fails. The one-shot
    // reboot exception must not enable another attempt on a daemon restart.
    {
        use crate::engine::controller::{INTENT_FILE, read_engine_intent, simulate_previous_boot};
        simulate_previous_boot(&paths.state);
        let fault = FaultPlan::new()
            .at(
                &format!("settings.write.before_rename/llama.cpp-{OTHER}.validations.json"),
                Action::Error(Errno::Enospc),
            )
            .scoped(&dir)
            .install();
        for _ in 0..2 {
            let (controller, _) = Box::pin(EngineController::initialize(
                &paths,
                Some(EnginePlan::Llama(plan.clone())),
                None,
            ))
            .await
            .unwrap();
            let status = controller.monitor();
            assert!(status.inhibited && status.process_id.is_none());
            assert!(read_engine_intent(&paths.state).unwrap().is_inhibited());
            assert_eq!(children.lock().unwrap().len(), 1);
            assert!(read_applied(&paths.state).unwrap().is_none());
        }
        assert!(fault.hits("settings.write.before_rename") > 0);
        drop(fault);
        let pid = children.lock().unwrap()[0];
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        std::fs::remove_file(paths.state.join(INTENT_FILE)).unwrap();
    }

    // The companion history is the last rename. A second failure while
    // restoring the primary history leaves a private, uncommitted prefix.
    for interrupt_undo in [false, true] {
        let mut failures = FaultPlan::new()
            .at(
                &format!("settings.write.before_rename/llama.cpp-{OTHER}.validations.json"),
                Action::Error(Errno::Enospc),
            )
            .scoped(&dir);
        if interrupt_undo {
            failures = failures
                .at(
                    &format!("settings.write.before_rename/llama.cpp-{PRIMARY}.validations.json"),
                    Action::Error(Errno::Eio),
                )
                .on_hit(2)
                .scoped(&dir);
        }
        let fault = failures.install();
        let result = Box::pin(EngineController::initialize(
            &paths,
            Some(EnginePlan::Llama(plan.clone())),
            None,
        ))
        .await;
        assert!(result.is_err());
        assert!(fault.hits("settings.write.before_rename") > 0);
        drop(fault);
        assert!(read_applied(&paths.state).unwrap().is_none());
        let pid = *children.lock().unwrap().last().unwrap();
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        assert_eq!(current[0].exists(), interrupt_undo);
        assert!(!current[1].exists());
        assert_eq!(dir.join(".worker-restore.json").exists(), interrupt_undo);
    }

    // A new controller must repair the partial write before resolving
    // either alias. Directory barriers that failed once can be retried.
    let fault = FaultPlan::new()
        .at(
            &format!("settings.write.after_rename/llama.cpp-{OTHER}.validations.json"),
            Action::Error(Errno::Eio),
        )
        .scoped(&dir)
        .install();
    let (mut controller, _) = Box::pin(EngineController::initialize(
        &paths,
        Some(EnginePlan::Llama(plan)),
        None,
    ))
    .await
    .unwrap();
    assert_eq!(fault.hits("settings.write.after_rename"), 1);
    drop(fault);
    assert_eq!(children.lock().unwrap().len(), 4);
    assert!(!dir.join(".worker-restore.json").exists());
    let applied = read_applied(&paths.state).unwrap().unwrap();
    assert_eq!(applied.models.len(), 1);
    for receipt in receipts {
        let ReceiptLookup::Matched(restored) = read_receipt(&paths.state, &receipt.profile) else {
            panic!("missing restored measurement")
        };
        assert_ne!(receipt.digest(), restored.digest());
        let validations::Stored::Read(entries) =
            validations::read_validations(&paths.state, "llama.cpp", &restored.profile.model)
        else {
            panic!("missing restored history")
        };
        assert_eq!(entries[0].receipt_digest, restored.digest());
    }
    controller
        .command(&paths, EngineCommand::Stop { force: false })
        .await
        .unwrap();
}

#[tokio::test]
async fn automatic_placement_uses_the_actual_free_memory_of_each_card() {
    use crate::capacity::host::gpu::{
        GpuFreeMemory,
        tests::{FIRST, SECOND, indexed},
    };
    let root = tempfile::tempdir().unwrap();
    let (plan, paths) = fixture(root.path());
    let mut full = None;
    for (generation, (first_free, second_free, expected)) in [
        (24_564, 24_564, 5),
        (24_000, 24_000, 5),
        (21_500, 21_500, 4),
        (24_564, 2_000, 1),
        (1_000, 24_564, 1),
    ]
    .into_iter()
    .enumerate()
    {
        let mut inventory = two_rtx_4090s();
        inventory.details = Some(vec![indexed(FIRST, 0), indexed(SECOND, 1)]);
        inventory.free = vec![
            GpuFreeMemory {
                uuid: SECOND.into(),
                free_mib: Some(second_free),
            },
            GpuFreeMemory {
                uuid: FIRST.into(),
                free_mib: Some(first_free),
            },
        ];
        let plan = plan.clone().with_inventory(Arc::new(inventory));
        let runtime = private(root.path().join(format!("auto-{generation}")));
        let mut work = PathBuf::new();
        let (config, mut engine) = plan
            .start_with(
                &paths,
                false,
                None,
                None,
                |first, others, stores, worker| {
                    work = first.working_directory.clone();
                    assert_eq!(
                        worker.sequences(),
                        expected,
                        "available {first_free}, {second_free}"
                    );
                    launch_fixture_worker(first, others, stores, runtime, worker)
                },
            )
            .await
            .unwrap();
        let preset = std::fs::read_to_string(work.join("models.ini")).unwrap();
        assert_eq!(config.capacity.limit, 262_144);
        assert_eq!(engine.fixed_pools().count(), usize::from(expected > 1));
        let choices = GenerationCapacity::new(&config).choices;
        let maximum = choices.effective(Some(u64::MAX));
        assert_eq!(choices.effective(None), 262_144);
        if expected == 5 {
            let live = engine.launched_on.as_ref().unwrap();
            let now = tokio::time::Instant::now();
            // A partial cache gets a memory check, never an unconditional restart.
            assert!(live.retry_at().is_none());
            assert!(!live.cache_check_due(now));
            let later = now + std::time::Duration::from_secs(60);
            if let Some(ceiling) = full {
                assert!(maximum < ceiling);
                assert!(live.cache_check_due(later));
                assert!(!live.can_expand_cache(&plan));
            } else {
                full = Some(maximum);
                assert!(!live.cache_check_due(later));
            }
        }
        if expected > 1 {
            let physical = maximum + 1024 + 256 * u64::from(expected);
            assert!(physical.is_multiple_of(crate::capacity::plan::GRANULARITY));
            assert!(maximum > u64::from(expected) * 131_072 + 4096);
            assert!(maximum < u64::from(expected + 1) * 131_072);
            assert!(preset.contains(&format!("parallel = {expected}\n")));
            assert!(preset.contains("kv-unified = true\n"));
            assert!(preset.contains(&format!("ctx-size = {physical}\n")));
        } else {
            assert_eq!(maximum, 262_144);
        }
        drop(config);
        engine.stop_owned().await.unwrap();
    }
}

#[tokio::test]
async fn early_parallel_exit_retries_once_on_the_same_cards_and_context() {
    use crate::capacity::host::gpu::{
        GpuFreeMemory,
        tests::{FIRST, SECOND},
    };
    let root = tempfile::tempdir().unwrap();
    let (plan, paths) = fixture(root.path());
    let mut inventory = two_rtx_4090s();
    inventory.free = [FIRST, SECOND]
        .map(|uuid| GpuFreeMemory {
            uuid: uuid.into(),
            free_mib: Some(24_564),
        })
        .into();
    let plan = plan.with_inventory(Arc::new(inventory));
    let mut attempts = Vec::new();
    let (config, mut engine) = plan
        .start_recovering(
            &paths,
            false,
            None,
            None,
            |first, others, stores, worker| {
                assert_eq!(first.context_tokens, 262_144);
                attempts.push(worker.sequences());
                let dir = private(root.path().join(format!("trial-{}", attempts.len())));
                async move {
                    if worker.sequences() > 1 {
                        return Err(LlamaError::StartupExit);
                    }
                    launch_fixture_worker(first, others, stores, dir, worker).await
                }
            },
        )
        .await
        .unwrap();
    assert_eq!(attempts, [5, 1]);
    assert!(config.launched.as_ref().unwrap().worker.is_none());
    let devices = engine.launched_on.as_mut().unwrap();
    assert_eq!(devices.used.len(), 2);
    assert!(devices.retry_at().is_none());
    devices.published(tokio::time::Instant::now());
    assert!(devices.retry_at().is_some());
    drop(config);
    engine.stop_owned().await.unwrap();
}

mod demand;
mod rotation;
