//! A daemon with a managed llama.cpp engine, whose production routers are
//! the test binary's fixture router started without a GPU, and scripted
//! probe measurements whose probe engine is a real process holding the
//! engine lease, in private directories whose paths hold spaces. Design
//! section 9.3, items 1 and 9.

#![cfg(target_os = "linux")]

use super::script::{ProbeScript, ScriptedResult};
use crate::{
    Client, RuntimeError, RuntimePaths,
    capacity::{read_applied, read_capacity_history},
    engine::{
        ManagedLlamaPlan,
        linux_managed::RouterLaunch,
        linux_provision,
        llama::{
            engine_lease,
            tests::linux::{launch_failing_router, launch_fixture_router},
        },
    },
    server::{ServeOptions, serve_with_options},
    settings::{CapacitySettings, ManagedLlamaSettings},
};
use quip_types::*;
use std::{
    fs,
    future::Future,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::sync::oneshot;

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), future)
        .await
        .expect("bounded test step timed out")
}

fn private(path: PathBuf) -> PathBuf {
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    path.canonicalize().unwrap()
}

/// The `generation-*` and `probe-*` directories under the engine lease.
fn directories(lease: &Path, prefix: &str) -> Vec<PathBuf> {
    fs::read_dir(lease)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(prefix)
        })
        .collect()
}

/// The `ctx-size` and `predict` lines the only production generation's
/// router was started with.
fn staged(lease: &Path) -> String {
    let generations = directories(lease, "generation-");
    let [generation] = generations.as_slice() else {
        panic!("one production generation: {generations:?}");
    };
    // The fixture router records its arguments where it runs.
    let arguments = fs::read_to_string(generation.join("router-args")).unwrap();
    assert!(
        arguments.contains("--models-preset\nmodels.ini\n"),
        "{arguments}"
    );
    fs::read_to_string(generation.join("models.ini"))
        .unwrap()
        .lines()
        .filter(|line| line.starts_with("ctx-size") || line.starts_with("predict"))
        .collect::<Vec<_>>()
        .join("\n")
}

async fn ask(client: &mut Client, action: ClientAction) -> Result<ServerResult, ProtocolError> {
    match bounded(client.request(action)).await {
        Ok(result) => Ok(result),
        Err(RuntimeError::Remote(error)) => Err(error),
        Err(error) => panic!("request failed: {error}"),
    }
}

async fn capacity(client: &mut Client, command: CapacityCommand) -> CapacityStatus {
    match ask(client, ClientAction::Capacity(Box::new(command))).await {
        Ok(ServerResult::Capacity(status)) => *status,
        other => panic!("expected capacity status, got {other:?}"),
    }
}

async fn engine(client: &mut Client, command: EngineCommand) -> EngineStatus {
    match ask(client, ClientAction::Engine(command)).await {
        Ok(ServerResult::Engine(status)) => status,
        other => panic!("expected engine status, got {other:?}"),
    }
}

/// Start an idle probe and wait for it to end.
async fn probe(client: &mut Client) -> CapacityRun {
    capacity(
        client,
        CapacityCommand::Start(CapacityProbeRequest {
            start: CapacityStart::Idle,
            ..CapacityProbeRequest::default()
        }),
    )
    .await;
    finished(client).await
}

async fn finished(client: &mut Client) -> CapacityRun {
    bounded(async {
        loop {
            if let Some(run) = capacity(client, CapacityCommand::Status).await.run
                && run.phase.is_finished()
            {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
}

/// An idle probe stops the production router, measures while its probe
/// engine holds the lease, and relaunches production with the receipt it
/// applied: the router runs with the new `ctx-size`, `applied.json` and
/// the history record it, and no probe directory is left. A launch that
/// fails with the next receipt puts the previous one back and relaunches
/// with it. Once the engine stops, nothing holds the lease.
#[tokio::test]
async fn a_llama_probe_stages_its_context_for_the_router_and_rolls_back_a_failed_launch() {
    let root = tempfile::tempdir().unwrap();
    let config = private(root.path().join("config dir"));
    let state = private(root.path().join("state dir"));
    let runtimes = private(root.path().join("router runtimes"));
    let (plan, settings) = ManagedLlamaPlan::fixture(
        config.clone(),
        state.clone(),
        ManagedLlamaSettings::default(),
        std::env::current_exe().unwrap(),
    );
    let store = crate::SettingsStore::open(&config).unwrap();
    let initial = store.initialize(settings).unwrap();
    let paths = RuntimePaths::new(state.clone(), config).unwrap();
    // A daemon run makes the state directory Quip's before the fixture
    // writes into it.
    bounded(crate::server::serve(paths.clone(), async {}))
        .await
        .unwrap();
    linux_provision::sparse_installed_fixture(&state.join("llama-environments"));
    let profile = plan.probe_target().await.unwrap().0.profile;
    let failures = Arc::new(Mutex::new(0_u32));
    let launch: RouterLaunch = {
        let (failures, launches) = (failures.clone(), Arc::new(AtomicU32::new(0)));
        Arc::new(move |config, others, _| {
            assert!(others.is_empty());
            // A fresh runtime each time, so no launch rewrites a script
            // another one runs.
            let launch = launches.fetch_add(1, Ordering::SeqCst);
            let runtime = private(runtimes.join(format!("launch {launch}")));
            let fail = {
                let mut left = failures.lock().unwrap();
                let fail = *left > 0;
                *left = left.saturating_sub(1);
                fail
            };
            Box::pin(async move {
                if fail {
                    launch_failing_router(config, runtime).await
                } else {
                    launch_fixture_router(config, runtime).await
                }
            })
        })
    };
    let script = ProbeScript::new(Some(ScriptedResult {
        context_tokens: 184_320,
        instances: 1,
    }));
    let (shutdown, stopped) = oneshot::channel::<()>();
    let options = ServeOptions {
        managed_llama: Some(plan.with_launch(launch)),
        probe_script: Some(script.clone()),
        ..ServeOptions::default()
    };
    let daemon = tokio::spawn({
        let paths = paths.clone();
        async move {
            serve_with_options(paths, options, async {
                let _ = stopped.await;
            })
            .await
        }
    });
    let connected = bounded(async {
        loop {
            match Client::connect(&paths).await {
                Ok(client) => return Some(client),
                Err(_) if !daemon.is_finished() => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(_) => return None,
            }
        }
    })
    .await;
    let Some(mut client) = connected else {
        panic!("the daemon did not start: {:?}", daemon.await.unwrap());
    };
    let lease = state.join("managed-llama");
    // Without a receipt, the shipped default context.
    assert_eq!(staged(&lease), "ctx-size = 131072\npredict = 16384");
    let first = engine(&mut client, EngineCommand::Status).await;
    assert_eq!(first.backend, EngineBackend::LlamaCpp);
    assert!(first.process_id.is_some());

    let status = capacity(&mut client, CapacityCommand::Status).await;
    assert_eq!(status.probe_model.as_ref(), Some(&profile.model));
    // An ordinary one-GPU fixture cannot run the two-slot diagnostic.
    // Refuse before draining, starting the script or stopping the router.
    let overlap = || {
        ClientAction::Capacity(Box::new(CapacityCommand::Overlap {
            start: CapacityStart::Idle,
            wait_seconds: None,
        }))
    };
    let refused = ask(&mut client, overlap()).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
    assert_eq!(
        engine(&mut client, EngineCommand::Status).await.process_id,
        first.process_id
    );
    assert_eq!(
        capacity(&mut client, CapacityCommand::Status).await.run,
        status.run
    );
    let probe_model = |model: &str| CapacityCommand::ProbeModel {
        model: model.into(),
        request: CapacityProbeRequest {
            start: CapacityStart::Idle,
            ..Default::default()
        },
    };
    // A settings edit and a different daemon target must each invalidate
    // a plan before it stops production.
    let mut changed = initial.settings.clone();
    let crate::ExecutionSettings::ManagedLlamaCpp(managed) = &mut changed.execution else {
        unreachable!()
    };
    managed.model = "qwen4-standard".into();
    assert_ne!(managed.model, profile.model);
    let changed = store.update(&initial.stamp, changed).unwrap();
    for model in [profile.model.as_str(), "qwen4-standard"] {
        let command = ClientAction::Capacity(Box::new(probe_model(model)));
        let error = ask(&mut client, command).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict);
    }
    assert_eq!(
        engine(&mut client, EngineCommand::Status).await.process_id,
        first.process_id
    );
    store.update(&changed.stamp, initial.settings).unwrap();
    let started = capacity(&mut client, probe_model(&profile.model)).await;
    assert_eq!(started.probe_model, status.probe_model);
    bounded(script.measuring()).await;
    // A delayed cancellation from an earlier run cannot stop this one.
    let active = &started.run.as_ref().unwrap().run_id;
    let busy = ask(&mut client, overlap()).await.unwrap_err();
    assert_eq!(busy.code, ErrorCode::Busy);
    assert!(busy.message.contains(active));
    let stale = CapacityCommand::CancelObserved {
        run_id: "previous".into(),
    };
    let error = ask(&mut client, ClientAction::Capacity(Box::new(stale)))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
    for (model, run_id) in [
        (profile.model.as_str(), "previous"),
        ("other", active.as_str()),
    ] {
        let stale = CapacityCommand::CancelRun {
            model: model.into(),
            run_id: run_id.into(),
        };
        let error = ask(&mut client, ClientAction::Capacity(Box::new(stale)))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict);
    }
    script.release();
    let run = finished(&mut client).await;
    assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
    assert_eq!(run.before.unwrap().context_tokens, 131_072);
    assert_eq!(run.after.as_ref().unwrap().context_tokens, 184_320);
    assert_eq!(run.after.unwrap().instances, 1);
    assert_eq!(staged(&lease), "ctx-size = 184320\npredict = 23040");
    let receipt = crate::capacity::current_receipt(&state, &profile).unwrap();
    assert_eq!(receipt.context_tokens, 184_320);
    let applied = read_applied(&state).unwrap().unwrap();
    assert_eq!(applied.receipt_digest, Some(receipt.digest()));
    assert_eq!((applied.context_tokens, applied.instances), (184_320, 1));
    let status = capacity(&mut client, CapacityCommand::Status).await;
    assert_eq!(status.backend, EngineBackend::LlamaCpp);
    assert_eq!(status.current.unwrap().context_tokens, 184_320);
    let relaunched = engine(&mut client, EngineCommand::Status).await;
    assert!(relaunched.process_id.is_some());
    assert_ne!(relaunched.process_id, first.process_id);
    assert!(directories(&lease, "probe-").is_empty());
    assert_eq!(script.engine(), None);
    let history = read_capacity_history(&state).unwrap().unwrap();
    let [event] = history.events.as_slice() else {
        panic!("one history entry: {history:?}");
    };
    assert_eq!(
        (
            event.before.as_ref().unwrap().context_tokens,
            event.after.context_tokens
        ),
        (131_072, 184_320)
    );

    // The launch with the next receipt fails once.
    script.set_result(Some(ScriptedResult {
        context_tokens: 131_072,
        instances: 1,
    }));
    *failures.lock().unwrap() = 1;
    let run = probe(&mut client).await;
    assert_eq!(run.phase, CapacityPhase::Failed, "{run:?}");
    assert!(
        run.detail
            .as_deref()
            .unwrap()
            .contains("previous limits are restored"),
        "{run:?}"
    );
    assert_eq!(*failures.lock().unwrap(), 0);
    assert_eq!(
        crate::capacity::current_receipt(&state, &profile),
        Some(receipt.clone())
    );
    assert_eq!(staged(&lease), "ctx-size = 184320\npredict = 23040");
    let applied = read_applied(&state).unwrap().unwrap();
    assert_eq!(applied.receipt_digest, Some(receipt.digest()));
    assert_eq!(applied.context_tokens, 184_320);
    assert!(
        engine(&mut client, EngineCommand::Status)
            .await
            .process_id
            .is_some()
    );
    assert!(directories(&lease, "probe-").is_empty());

    // A rollback disk error leaves Applying on disk and the engine
    // stopped. Start and restart must recover in this same daemon before
    // reading or recording a new production generation.
    for command in [
        EngineCommand::Start,
        EngineCommand::Restart { force: false },
    ] {
        use crate::capacity::{ProbePhase, read_probe_run, receipt_path};
        use quip_types::fault::{Action, Errno, FaultPlan};
        let path = receipt_path(&state, &profile);
        let name = path.file_name().unwrap().to_str().unwrap();
        let fault = FaultPlan::new()
            .at(
                &format!("settings.write.before_rename/{name}"),
                Action::Error(Errno::Eio),
            )
            .on_hit(2)
            .scoped(path.parent().unwrap())
            .install();
        *failures.lock().unwrap() = 1;
        let run = probe(&mut client).await;
        assert_eq!(run.phase, CapacityPhase::Failed, "{run:?}");
        assert_eq!(fault.hits("settings.write.before_rename"), 2);
        drop(fault);
        assert_eq!(
            read_probe_run(&state).unwrap().unwrap().phase,
            ProbePhase::Applying
        );
        assert!(
            engine(&mut client, EngineCommand::Status)
                .await
                .process_id
                .is_none()
        );
        assert_eq!(
            crate::capacity::current_receipt(&state, &profile)
                .unwrap()
                .context_tokens,
            131_072
        );
        assert!(engine(&mut client, command).await.process_id.is_some());
        assert_eq!(
            read_probe_run(&state).unwrap().unwrap().phase,
            ProbePhase::Interrupted
        );
        assert_eq!(
            crate::capacity::current_receipt(&state, &profile),
            Some(receipt.clone())
        );
        assert_eq!(
            read_applied(&state).unwrap().unwrap().receipt_digest,
            Some(receipt.digest())
        );
        assert_eq!(staged(&lease), "ctx-size = 184320\npredict = 23040");
    }

    // Production holds the lease while it runs, and once it has stopped
    // nothing does.
    assert!(engine_lease(&lease).is_err());
    let stopped = engine(&mut client, EngineCommand::Stop { force: false }).await;
    assert_eq!((stopped.process_id, stopped.inhibited), (None, true));
    drop(engine_lease(&lease).unwrap());
    drop(client);
    shutdown.send(()).unwrap();
    bounded(daemon).await.unwrap().unwrap();
}

#[cfg(target_arch = "x86_64")]
mod gpu_edits {
    use super::*;
    use crate::{
        SettingsStore,
        capacity::host::{
            GpuChoice,
            gpu::tests::{FIRST, FakeGpus, SECOND, THIRD, device},
        },
        engine::{
            controller::{EngineController, EnginePlan, ProbeStop, SwapCheck, SwapEnd},
            linux_managed::GpuChoiceReader,
        },
    };

    fn choose(store: &SettingsStore, uuid: &str) {
        let stamp = store.load().unwrap().stamp;
        store
            .set(&stamp, "capacity.gpus", Some(&format!("[\"{uuid}\"]")))
            .unwrap();
    }

    fn two_gpu_plan(root: &Path) -> (ManagedLlamaPlan, SettingsStore, RuntimePaths) {
        let config = private(root.join("config dir"));
        let state = private(root.join("state dir"));
        let (plan, settings) = ManagedLlamaPlan::fixture(
            config.clone(),
            state.clone(),
            ManagedLlamaSettings::default(),
            std::env::current_exe().unwrap(),
        );
        let paths = RuntimePaths::new(state.clone(), config).unwrap();
        linux_provision::sparse_installed_fixture(&state.join("llama-environments"));
        let store = SettingsStore::open(&paths.config).unwrap();
        store.initialize(settings).unwrap();
        choose(&store, FIRST);
        let gpu = |id| device(id, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "595.91.07");
        let plan = plan
            .with_gpu_choice(GpuChoiceReader::new(Some(store.clone()), GpuChoice::All))
            .with_inventory(Arc::new(FakeGpus {
                devices: vec![gpu(FIRST), gpu(SECOND)],
                details: Some(Vec::new()),
                ..Default::default()
            }));
        (plan, store, paths)
    }

    /// Hand a live CPU fixture back to the controller as a timed-out stop
    /// would. Only an explicit command may touch the router, and even a
    /// successful reap cannot give up the leases before recovery is saved.
    #[tokio::test]
    async fn a_retained_probe_blocks_launch_and_holds_both_leases_until_recovery() {
        use super::super::{
            PendingProbe, ProbeProcess, engines::engine_identity, process_identity, recorded_run,
        };
        use crate::{
            capacity::{
                CAPACITY_RECORD_SCHEMA_VERSION, ProbePhase, ProbeRun, read_probe_run,
                write_probe_run,
            },
            engine::{
                controller::{INHIBITED, INTENT_FILE, read_engine_intent},
                llama::tests::linux::launch_fixture_probe_router,
                weight_removal,
            },
            settings::filesystem::Directory,
        };

        let root = tempfile::tempdir().unwrap();
        let (plan, store, paths) = two_gpu_plan(root.path());
        let profile = plan.probe_target().await.unwrap().0.profile;
        let weights = store
            .load()
            .unwrap()
            .settings
            .model_storage
            .destination(&paths.config, &profile.model)
            .unwrap();
        let weights = Directory::open(&weights).unwrap().unwrap();
        let lease = paths.state.join("managed-llama");
        Directory::open(&paths.state)
            .unwrap()
            .unwrap()
            .write(INTENT_FILE, INHIBITED, || Ok(()))
            .unwrap();
        let plan = plan.with_launch(Arc::new(|_, _, _| panic!("unexpected production launch")));
        let (mut controller, _) =
            EngineController::initialize(&paths, Some(EnginePlan::Llama(plan)), None)
                .await
                .unwrap();
        let managed = controller.managed.as_mut().unwrap();
        managed.record_intent(false).unwrap();
        let EnginePlan::Llama(plan) = managed.plan.as_ref() else {
            unreachable!();
        };
        let run_id = "retained";
        let probe = plan.begin_probe(&paths, run_id).await.unwrap();
        let runtime = private(root.path().join("probe runtime"));
        let router = plan
            .start_probe_with(&probe, 65_536, false, None, |config, preset| {
                launch_fixture_probe_router(config, preset, runtime)
            })
            .await
            .unwrap();
        let pid = router.pid();
        let directory = probe.directory().to_owned();
        let run = ProbeRun {
            schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
            run_id: run_id.into(),
            phase: ProbePhase::Measuring,
            backend: profile.backend,
            model: profile.model,
            started_at_ms: 1,
            updated_at_ms: 2,
            engine: Some(engine_identity(pid, &directory).unwrap()),
            previous_receipt: None,
            candidate: None,
            detail: Some("shutdown pending".into()),
            measurements: None,
        };
        write_probe_run(&paths.state, &run).unwrap();
        managed.retain_probe(Box::new(PendingProbe {
            process: ProbeProcess::Llama(Box::new(router)),
            probe,
            identity: run.engine.clone(),
            run_id: run_id.into(),
        }));
        assert!(read_engine_intent(&paths.state).unwrap().is_inhibited());
        assert!(managed.confirm_retired().await.is_err());
        let mut shown = recorded_run(&run);
        shown.phase = CapacityPhase::Failed;
        controller.last_probe = Some(shown);
        let status = controller
            .command(&paths, EngineCommand::Status)
            .await
            .unwrap();
        assert!(status.inhibited && status.process_id.is_none());
        let Err(refused) = controller.begin_probe(&paths, Default::default()).await else {
            panic!("unexpected second probe");
        };
        let (mut controller, refusal) = *refused;
        assert_eq!(refusal.code, ErrorCode::Busy);
        assert!(!controller.needs_relaunch());
        assert!(process_identity(pid).is_some());
        assert!(engine_lease(&lease).is_err());
        assert!(weight_removal::exclusive(&weights, None).is_err());
        assert!(directory.is_dir());

        // A conflicting record cannot be overwritten, even after exit.
        let mut other = run.clone();
        other.run_id = "different".into();
        write_probe_run(&paths.state, &other).unwrap();
        assert!(
            controller
                .command(&paths, EngineCommand::Start)
                .await
                .is_err()
        );
        assert!(process_identity(pid).is_none());
        assert_eq!(read_probe_run(&paths.state).unwrap(), Some(other));
        assert!(directory.is_dir());
        assert!(engine_lease(&lease).is_err());
        assert!(weight_removal::exclusive(&weights, None).is_err());

        let mut reused = run.clone();
        reused.engine.as_mut().unwrap().start_time += 1;
        write_probe_run(&paths.state, &reused).unwrap();
        assert!(
            controller
                .command(&paths, EngineCommand::Start)
                .await
                .is_err()
        );
        assert_eq!(read_probe_run(&paths.state).unwrap(), Some(reused));
        assert!(directory.is_dir());

        write_probe_run(&paths.state, &run).unwrap();
        let stopped = controller
            .command(&paths, EngineCommand::Stop { force: false })
            .await
            .unwrap();
        assert!(stopped.inhibited && stopped.process_id.is_none());
        let ended = read_probe_run(&paths.state).unwrap().unwrap();
        assert_eq!(ended.phase, ProbePhase::Failed);
        assert!(ended.engine.is_none());
        assert_ne!(ended.detail, run.detail);
        assert_eq!(
            controller.capacity_status(&paths).run.unwrap().detail,
            ended.detail
        );
        assert!(!directory.exists());
        drop(engine_lease(&lease).unwrap());
        drop(weight_removal::exclusive(&weights, None).unwrap());
    }

    #[tokio::test]
    async fn a_retained_process_cannot_stand_in_for_restored_routes() {
        use super::super::{
            DEFAULT_PROBE_WAIT, DaemonHost, ProbeCancel, ProbeHost, ProductionError,
        };

        let root = tempfile::tempdir().unwrap();
        let (plan, store, paths) = two_gpu_plan(root.path());
        let observed = plan.clone().with_cold_pair();
        let runtime = Mutex::new(Some(private(root.path().join("router runtime"))));
        let launch: RouterLaunch = Arc::new(move |config, others, _| {
            assert!(others.is_empty());
            let path = runtime.lock().unwrap().take().expect("unexpected relaunch");
            Box::pin(launch_fixture_router(config, path))
        });
        let (controller, _) = EngineController::initialize(
            &paths,
            Some(EnginePlan::Llama(plan.with_launch(launch))),
            None,
        )
        .await
        .unwrap();
        let routes = controller.routes().unwrap();
        let pid = controller.monitor().process_id.unwrap();
        // A valid two-card cap saved after daemon startup takes effect
        // without rebuilding the original plan. The diagnostic sees both
        // devices before it waits for the running request to finish.
        let initial = store.load().unwrap();
        let mut saved = initial.settings;
        saved.capacity.gpus = GpuChoice::AllCapped(94);
        store.update(&initial.stamp, saved).unwrap();
        let (target, inventory) = observed.probe_target().await.unwrap();
        let check = Arc::new(
            super::super::engines::overlap::Overlap::bind(
                &observed,
                &paths,
                &target,
                inventory.reading.as_deref().unwrap(),
            )
            .unwrap(),
        );
        check
            .before_stop(&EnginePlan::Llama(observed.clone()), &paths)
            .await
            .unwrap();
        check.check_settings(&paths).unwrap();
        let mut host = DaemonHost {
            controller,
            paths: paths.clone(),
            launch_gpus: None,
            saved_plan: None,
            overlap: Some(check.clone()),
            previous_gpus: None,
            previous_models: None,
            policy: CapacityStart::TurnBoundary,
            wait: DEFAULT_PROBE_WAIT,
            cancel: ProbeCancel::new(),
            flags: Arc::default(),
            guard: None,
            left_stopped: false,
        };
        bounded(host.drained()).await;
        // The host presented by the serving fixture no longer matches the
        // preflight inventory. No settings have changed since preflight.
        assert!(matches!(
            host.stop_production().await,
            Err(ProductionError::Busy(reason)) if reason.contains("overlap diagnostic")
        ));
        assert_eq!(host.controller.monitor().process_id, Some(pid));
        assert!(routes.is_available());
        check.check_settings(&paths).unwrap();

        // A save also invalidates the last synchronous check, even if
        // it happens after the driver refresh while acquiring the permit.
        let previous = store.load().unwrap();
        let mut edit = previous.settings;
        edit.auto_update = !edit.auto_update;
        store.update(&previous.stamp, edit).unwrap();
        assert!(matches!(
            check.check_settings(&paths),
            Err(ProductionError::Busy(reason)) if reason.contains("overlap diagnostic")
        ));
        assert!(
            check
                .before_stop(&EnginePlan::Llama(observed), &paths)
                .await
                .is_err()
        );
        host.overlap = None;
        // A stop refused before revocation leaves the original routes intact.
        host.restore_production().await.unwrap();
        // Simulate the state after a rejected launch fails to stop. The
        // drain barrier keeps requests waiting until the host reopens.
        routes.revoke();
        assert!(routes.is_available());
        let result = host.restore_production().await;
        host.reopen().await;
        let retained = host.controller.monitor().process_id;
        let available = routes.is_available();
        host.controller
            .command(&paths, EngineCommand::Stop { force: true })
            .await
            .unwrap();
        assert_eq!(retained, Some(pid));
        assert!(!available);
        let error = result.unwrap_err();
        assert!(error.contains("quip engine status"), "{error}");
        assert!(error.contains("wait for it to exit"), "{error}");
    }

    /// Production starts on FIRST. Save another choice while the probe
    /// holds the lease, then poll the watcher only after the probe ends.
    async fn edit_during_probe(
        measured: &str,
        saved: &str,
        expected: CapacityPhase,
        stop: Option<ProbeStop>,
    ) {
        let root = tempfile::tempdir().unwrap();
        let (plan, store, paths) = two_gpu_plan(root.path());
        let state = paths.state.clone();
        let runtimes = private(root.path().join("router runtimes"));
        let previous = crate::capacity::CapacityReceipt::new(
            plan.probe_target().await.unwrap().0.profile,
            131_072,
            crate::now_ms(),
            "previous measurement on the first GPU",
        );
        crate::capacity::write_receipt(&state, &previous).unwrap();
        let launches = Arc::new(Mutex::new(Vec::new()));
        let launch: RouterLaunch = {
            let launches = launches.clone();
            Arc::new(move |config, others, _| {
                assert!(others.is_empty());
                let selected = config.gpu_reading.as_ref().unwrap().facts().used;
                let mut launches = launches.lock().unwrap();
                let index = launches.len();
                // The CPU fixture alone would accept an empty selection.
                let fail = selected.is_empty() || (index == 1 && expected == CapacityPhase::Failed);
                launches.push(selected);
                let runtime = private(runtimes.join(format!("launch {index}")));
                Box::pin(async move {
                    if fail {
                        launch_failing_router(config, runtime).await
                    } else {
                        launch_fixture_router(config, runtime).await
                    }
                })
            })
        };
        let (mut controller, _) = EngineController::initialize(
            &paths,
            Some(EnginePlan::Llama(plan.with_launch(launch))),
            None,
        )
        .await
        .unwrap();
        let script = ProbeScript::new(Some(ScriptedResult {
            context_tokens: 184_320,
            instances: 1,
        }));
        controller.script_probes(script.clone());
        let mut watch = controller.gpu_watch().unwrap();
        let routes = controller.routes().unwrap();
        choose(&store, measured);
        let stamp = store.load().unwrap().stamp;
        let (handle, transition) = controller
            .begin_saved_gpu_probe(&paths, stamp)
            .await
            .unwrap_or_else(|error| panic!("probe refused: {:?}", error.1));
        let edit = async {
            script.measuring().await;
            choose(&store, saved);
            if let Some(stop) = stop {
                handle.stop(stop);
            } else {
                script.release();
            }
        };
        let ((mut controller, end), ()) = bounded(async { tokio::join!(transition, edit) }).await;
        assert_eq!(end.run.phase, expected, "{:?}", end.run);
        if stop == Some(ProbeStop::Daemon) {
            controller.ended_probe(&end);
            assert!(controller.needs_relaunch());
            assert!(!controller.has_process());
            assert_eq!(*launches.lock().unwrap(), [vec![FIRST]]);
            // The prepared shutdown was aborted. The server schedules
            // one relaunch when it reopens admission.
            bounded(controller.relaunch_after_probe(&paths))
                .await
                .unwrap();
            assert!(!controller.needs_relaunch());
        }
        assert!(controller.has_process());
        let applied = read_applied(&state).unwrap().unwrap();
        let history = read_capacity_history(&state).unwrap();
        if expected == CapacityPhase::Applied {
            assert_eq!(applied.gpus, [measured]);
            assert_eq!(applied.context_tokens, 184_320);
            assert!(applied.receipt_digest.is_some());
            assert_eq!(history.unwrap().events[0].after.context_tokens, 184_320);
            assert_eq!(
                end.run.after.unwrap().gpus,
                routes.gpus.ordinary().unwrap().labels
            );
        } else {
            assert_eq!(applied.gpus, [FIRST]);
            assert_eq!(applied.context_tokens, previous.context_tokens);
            assert_eq!(applied.receipt_digest, Some(previous.digest()));
            assert_eq!(
                crate::capacity::current_receipt(&state, &previous.profile),
                Some(previous)
            );
            assert!(history.is_none());
        }
        let mut attempts = vec![vec![FIRST]];
        if expected != CapacityPhase::Cancelled {
            attempts.push(vec![measured]);
        }
        if expected != CapacityPhase::Applied {
            attempts.push(vec![FIRST]);
        }
        assert_eq!(*launches.lock().unwrap(), attempts);

        // One tick observes the edit, the next poll awaits its inventory.
        bounded(watch.changed()).await;
        bounded(watch.changed()).await;
        let status = controller
            .command(&paths, EngineCommand::Status)
            .await
            .unwrap();
        let next = status.next_gpus.unwrap();
        if saved == THIRD {
            assert!(next.blocked.is_some());
            assert_eq!(routes.swap_check(), SwapCheck::None);
        } else {
            assert!(next.blocked.is_none());
            assert_eq!(routes.swap_check(), SwapCheck::Due);
            controller.begin_swap();
            let swap = bounded(controller.swap_inventory(&paths)).await.unwrap();
            controller.ended_swap();
            assert!(matches!(swap, SwapEnd::GpusChanged));
            attempts.push(vec![saved]);
            assert_eq!(*launches.lock().unwrap(), attempts);
            assert_eq!(read_applied(&state).unwrap().unwrap().gpus, [saved]);
        }
        controller
            .command(&paths, EngineCommand::Stop { force: false })
            .await
            .unwrap();
    }

    /// Probe SECOND, starting from a receipt on FIRST. The driver can
    /// report a different fingerprint for one read at apply, or an
    /// inhibited engine can have a different choice by the next start.
    async fn check_measured_launch(inhibited: bool, saved: &str, changed_driver: bool) {
        use crate::capacity::{
            CapacityReceipt, current_receipt,
            host::{HostFacts, LinuxFacts, PlatformFacts, linux::KernelGpu},
            read_report, write_receipt,
        };
        use std::sync::atomic::AtomicBool;

        let root = tempfile::tempdir().unwrap();
        let (plan, store, paths) = two_gpu_plan(root.path());
        let state = &paths.state;
        let runtimes = private(root.path().join("router runtimes"));
        let change_once = Arc::new(AtomicBool::new(false));
        let driver = change_once.clone();
        let plan = plan.with_host(Arc::new(move || HostFacts {
            os: "linux".into(),
            arch: "x86_64".into(),
            platform: PlatformFacts::Linux(LinuxFacts {
                gpus: [FIRST, SECOND]
                    .into_iter()
                    .map(|uuid| KernelGpu {
                        model: "NVIDIA GeForce RTX 4090".into(),
                        uuid: Some(uuid.into()),
                    })
                    .collect(),
                driver: Some(
                    if driver.swap(false, Ordering::SeqCst) {
                        "600.12.01"
                    } else {
                        "595.91.07"
                    }
                    .into(),
                ),
                ..Default::default()
            }),
        }));
        let previous = CapacityReceipt::new(
            plan.probe_target().await.unwrap().0.profile,
            131_072,
            crate::now_ms(),
            "previous measurement on the first GPU",
        );
        write_receipt(state, &previous).unwrap();
        choose(&store, SECOND);
        let measured = plan.probe_target().await.unwrap().0.profile;
        choose(&store, FIRST);

        let launches = Arc::new(Mutex::new(Vec::new()));
        let attempted = launches.clone();
        let launch: RouterLaunch = Arc::new(move |config, others, _| {
            assert!(others.is_empty());
            let mut attempted = attempted.lock().unwrap();
            let runtime = private(runtimes.join(format!("launch {}", attempted.len())));
            attempted.push(config.gpu_reading.as_ref().unwrap().facts().used);
            Box::pin(launch_fixture_router(config, runtime))
        });
        let (mut controller, _) = EngineController::initialize(
            &paths,
            Some(EnginePlan::Llama(plan.with_launch(launch))),
            None,
        )
        .await
        .unwrap();
        let applied = read_applied(state).unwrap().unwrap();
        assert_eq!(applied.receipt_digest, Some(previous.digest()));
        if inhibited {
            controller
                .command(&paths, EngineCommand::Stop { force: false })
                .await
                .unwrap();
        }
        let script = ProbeScript::new(Some(ScriptedResult {
            context_tokens: 184_320,
            instances: 1,
        }));
        controller.script_probes(script.clone());
        choose(&store, SECOND);
        let (_handle, transition) = controller
            .begin_saved_gpu_probe(&paths, store.load().unwrap().stamp)
            .await
            .unwrap_or_else(|error| panic!("probe refused: {:?}", error.1));
        let edit = async {
            script.measuring().await;
            if saved != SECOND {
                choose(&store, saved);
            }
            change_once.store(changed_driver, Ordering::SeqCst);
            script.release();
        };
        let ((mut controller, end), ()) = bounded(async { tokio::join!(transition, edit) }).await;
        let run = end.run;
        let report = read_report(state, &measured.backend, &measured.model)
            .unwrap()
            .unwrap();
        assert_eq!(report.run_id, run.run_id);
        assert_eq!(report.profile, measured);
        assert_eq!(report.decision.context_tokens, 184_320);
        let receipt = current_receipt(state, &measured).unwrap();
        let history = read_capacity_history(state).unwrap();
        if inhibited {
            assert!(!controller.has_process());
            assert!(
                controller
                    .command(&paths, EngineCommand::Status)
                    .await
                    .unwrap()
                    .inhibited
            );
            assert_eq!(*launches.lock().unwrap(), [vec![FIRST]]);
            assert_eq!(read_applied(state).unwrap(), Some(applied));
        }
        if changed_driver || saved != SECOND {
            assert_eq!(run.phase, CapacityPhase::Failed, "{run:?}");
            assert!(!run.applies_at_next_start);
            assert!(run.after.is_none());
            assert!(history.is_none());
            let detail = run.detail.as_deref().unwrap();
            assert!(
                detail.contains(if changed_driver {
                    "host, model or measurement changed"
                } else {
                    "selected GPUs changed"
                }),
                "{detail}"
            );
            assert_eq!(receipt, previous);
            if !inhibited {
                // The old driver is visible again at rollback. A fallback
                // launch on SECOND must never have reached the router.
                assert!(controller.has_process());
                assert_eq!(*launches.lock().unwrap(), [vec![FIRST], vec![FIRST]]);
                assert_eq!(
                    read_applied(state).unwrap().unwrap().receipt_digest,
                    Some(previous.digest())
                );
            } else if saved == FIRST {
                assert_eq!(
                    controller
                        .capacity_status(&paths)
                        .current
                        .unwrap()
                        .context_tokens,
                    131_072
                );
            }
        } else {
            assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
            assert!(run.applies_at_next_start);
            assert_eq!(run.after, controller.capacity_status(&paths).current);
            assert_eq!(run.after.as_ref().unwrap().context_tokens, 184_320);
            assert_eq!(receipt.profile, measured);
            let history = history.unwrap();
            let event = &history.events[0];
            assert_eq!(event.run_id, run.run_id);
            assert!(event.applies_at_next_start);
            assert_eq!(event.after.context_tokens, 184_320);
            controller
                .command(&paths, EngineCommand::Start)
                .await
                .unwrap();
            let started = read_applied(state).unwrap().unwrap();
            assert_eq!(started.gpus, [SECOND]);
            assert_eq!(started.receipt_digest, Some(receipt.digest()));
        }
        if controller.has_process() {
            controller
                .command(&paths, EngineCommand::Stop { force: false })
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_changed_host_with_the_same_gpu_cannot_apply_a_stale_receipt() {
        check_measured_launch(false, SECOND, true).await;
    }

    #[tokio::test]
    async fn an_inhibited_engine_promises_only_a_matching_measurement() {
        check_measured_launch(true, SECOND, false).await;
        check_measured_launch(true, SECOND, true).await;
        check_measured_launch(true, FIRST, false).await;
        check_measured_launch(true, THIRD, false).await;
    }

    #[tokio::test]
    async fn a_missing_late_choice_is_blocked_after_the_measured_launch() {
        edit_during_probe(SECOND, THIRD, CapacityPhase::Applied, None).await;
    }

    #[tokio::test]
    async fn a_valid_late_choice_is_a_separate_switch() {
        edit_during_probe(FIRST, SECOND, CapacityPhase::Applied, None).await;
    }

    #[tokio::test]
    async fn cancellation_restores_the_previous_gpus() {
        edit_during_probe(
            SECOND,
            THIRD,
            CapacityPhase::Cancelled,
            Some(ProbeStop::Cancel),
        )
        .await;
    }

    #[tokio::test]
    async fn aborting_shutdown_restores_production_despite_a_missing_late_choice() {
        edit_during_probe(
            SECOND,
            THIRD,
            CapacityPhase::Cancelled,
            Some(ProbeStop::Daemon),
        )
        .await;
    }

    #[tokio::test]
    async fn aborting_shutdown_restores_production_before_a_later_gpu_switch() {
        edit_during_probe(
            FIRST,
            SECOND,
            CapacityPhase::Cancelled,
            Some(ProbeStop::Daemon),
        )
        .await;
    }

    #[tokio::test]
    async fn a_failed_measured_launch_restores_the_previous_gpus() {
        edit_during_probe(SECOND, THIRD, CapacityPhase::Failed, None).await;
    }
}

/// Under `auto_probe = "idle"` a daemon with a managed llama.cpp engine
/// probes an unmeasured host by itself once nothing has run for the idle
/// window: the run is automatic, its measurement is started with the
/// automatic trigger, which refuses a cold page cache, and production
/// relaunches with the receipt it applied. The run record names it, so the
/// next automatic probe waits a day.
#[tokio::test]
async fn an_idle_llama_daemon_probes_an_unmeasured_host_by_itself() {
    use crate::capacity::probe::ProbeTrigger;
    let root = tempfile::tempdir().unwrap();
    let config = private(root.path().join("config dir"));
    let state = private(root.path().join("state dir"));
    let runtimes = private(root.path().join("router runtimes"));
    let (plan, _) = ManagedLlamaPlan::fixture(
        config.clone(),
        state.clone(),
        ManagedLlamaSettings::default(),
        std::env::current_exe().unwrap(),
    );
    let plan = plan.with_capacity(CapacitySettings {
        auto_probe: AutoProbe::Idle,
        ..CapacitySettings::default()
    });
    let paths = RuntimePaths::new(state.clone(), config).unwrap();
    bounded(crate::server::serve(paths.clone(), async {}))
        .await
        .unwrap();
    linux_provision::sparse_installed_fixture(&state.join("llama-environments"));
    let profile = plan.probe_target().await.unwrap().0.profile;
    let launch: RouterLaunch = {
        let launches = Arc::new(AtomicU32::new(0));
        Arc::new(move |config, others, _| {
            assert!(others.is_empty());
            let launch = launches.fetch_add(1, Ordering::SeqCst);
            let runtime = private(runtimes.join(format!("launch {launch}")));
            Box::pin(async move {
                // Inspect the initial preset before publishing the router.
                // A slow client may first connect after probing has begun.
                let generation = config.working_directory.clone();
                let engine = launch_fixture_router(config, runtime).await?;
                if launch == 0 {
                    assert_eq!(
                        staged(generation.parent().unwrap()),
                        "ctx-size = 131072\npredict = 16384"
                    );
                }
                Ok(engine)
            })
        })
    };
    let script = ProbeScript::new(Some(ScriptedResult {
        context_tokens: 184_320,
        instances: 1,
    }));
    let window = Duration::from_millis(1_500);
    let (shutdown, stopped) = oneshot::channel::<()>();
    let options = ServeOptions {
        managed_llama: Some(plan.with_launch(launch)),
        probe_script: Some(script.clone()),
        auto_probe_idle: Some(window),
        ..ServeOptions::default()
    };
    let started = std::time::Instant::now();
    let daemon = tokio::spawn({
        let paths = paths.clone();
        async move {
            serve_with_options(paths, options, async {
                let _ = stopped.await;
            })
            .await
        }
    });
    let connected = bounded(async {
        loop {
            match Client::connect(&paths).await {
                Ok(client) => return Some(client),
                Err(_) if !daemon.is_finished() => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(_) => return None,
            }
        }
    })
    .await;
    let Some(mut client) = connected else {
        panic!("the daemon did not start: {:?}", daemon.await.unwrap());
    };
    let lease = state.join("managed-llama");
    let pid = bounded(script.measuring()).await;
    assert!(started.elapsed() >= window, "{:?}", started.elapsed());
    let status = capacity(&mut client, CapacityCommand::Status).await;
    assert_eq!(status.auto_probe, AutoProbe::Idle);
    assert!(
        status
            .run
            .as_ref()
            .is_some_and(|run| run.automatic && !run.phase.is_finished()),
        "{status:?}"
    );
    bounded(super::script::refuse_update_during_transition(
        &paths,
        &mut client,
    ))
    .await;
    assert_eq!(script.engine(), Some(pid));
    script.release();

    let run = bounded(async {
        loop {
            if let Some(run) = capacity(&mut client, CapacityCommand::Status).await.run
                && run.automatic
                && run.phase.is_finished()
            {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert_eq!(run.run_id, status.run.unwrap().run_id);
    assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
    assert_eq!(run.before.unwrap().context_tokens, 131_072);
    assert_eq!(run.after.unwrap().context_tokens, 184_320);
    assert_eq!(script.trigger(), Some(ProbeTrigger::Automatic));
    assert_eq!(staged(&lease), "ctx-size = 184320\npredict = 23040");
    assert_eq!(
        crate::capacity::current_receipt(&state, &profile)
            .unwrap()
            .context_tokens,
        184_320
    );
    let record = crate::capacity::auto_probe::read_auto_probe(&state)
        .unwrap()
        .unwrap();
    assert_eq!(record.run_id, run.run_id);
    assert_eq!(
        (record.backend.as_str(), record.model.as_str()),
        (profile.backend.as_str(), profile.model.as_str())
    );
    assert!(directories(&lease, "probe-").is_empty());

    drop(client);
    shutdown.send(()).unwrap();
    bounded(daemon).await.unwrap().unwrap();
}

#[tokio::test]
async fn a_saved_probe_refuses_a_settings_edit_before_or_during_inventory() {
    let root = tempfile::tempdir().unwrap();
    let config = private(root.path().join("config"));
    let state = private(root.path().join("state"));
    let (plan, settings) = ManagedLlamaPlan::fixture(
        config.clone(),
        state.clone(),
        ManagedLlamaSettings::default(),
        std::env::current_exe().unwrap(),
    );
    let store = crate::SettingsStore::open(&config).unwrap();
    let first = store.initialize(settings).unwrap();
    let paths = RuntimePaths::new(state, config).unwrap();
    let (target, inventory) = plan.probe_target().await.unwrap();
    let model = target.profile.model;
    let reading = inventory.reading.as_deref();
    let accepts = |stamp| super::matches_saved_gpus(&paths, stamp, &model, reading);
    assert!(accepts(&first.stamp));
    assert!(!super::matches_saved_gpus(
        &paths,
        &first.stamp,
        "other",
        reading
    ));
    assert!(!super::matches_saved_gpus(
        &paths,
        &first.stamp,
        &model,
        None
    ));
    let mut changed = first.settings;
    changed.capacity.gpus =
        crate::capacity::host::GpuChoice::listed([crate::capacity::host::gpu::tests::FIRST]);
    let second = store.update(&first.stamp, changed).unwrap();
    assert!(!accepts(&first.stamp));
    assert!(!accepts(&second.stamp));
}
