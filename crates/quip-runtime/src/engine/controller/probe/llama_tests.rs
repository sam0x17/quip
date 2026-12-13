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
    let (plan, _) = ManagedLlamaPlan::fixture(
        config.clone(),
        state.clone(),
        ManagedLlamaSettings::default(),
        std::env::current_exe().unwrap(),
    );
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
        Arc::new(move |config| {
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
    script.release();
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
    assert_eq!(staged(&lease), "ctx-size = 32768\npredict = 4096");
    let first = engine(&mut client, EngineCommand::Status).await;
    assert_eq!(first.backend, EngineBackend::LlamaCpp);
    assert!(first.process_id.is_some());

    let run = probe(&mut client).await;
    assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
    assert_eq!(run.before.unwrap().context_tokens, 32_768);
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
        (32_768, 184_320)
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
        Arc::new(move |config| {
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
                        "ctx-size = 32768\npredict = 4096"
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
    bounded(script.measuring()).await;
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
    assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
    assert_eq!(run.before.unwrap().context_tokens, 32_768);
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
