//! Removal and inventory changes with verified, sparse GGUF files and
//! the fixture router. No probe, model load or real GPU is needed.

use super::*;
use crate::{
    SettingsStore,
    capacity::{CapacityReceipt, write_receipt},
    engine::{
        ManagedLlamaPlan,
        controller::{INHIBITED, INTENT_FILE, SwapCheck},
        linux_provision,
        llama::tests::linux::launch_fixture_router,
        llama_weights,
    },
    journal::{Job, JournalHandle},
    models::ModelEnvironment,
    settings::{LiveSettings, ManagedLlamaSettings, SettingsBaseline},
};
use quip_types::EngineCommand;

const FIRST: &str = "qwen4-abliterated";
const SECOND: &str = "qwen4-standard";

struct Fixture {
    _root: tempfile::TempDir,
    paths: RuntimePaths,
    store: SettingsStore,
}

impl Fixture {
    fn new() -> (Self, ManagedLlamaPlan) {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let paths = RuntimePaths::new(base.join("state"), base.join("config")).unwrap();
        Directory::create(&paths.state).unwrap();
        Directory::create(&paths.config).unwrap();
        linux_provision::sparse_installed_fixture(&paths.state.join("llama-environments"));
        let (plan, settings) = ManagedLlamaPlan::fixture(
            paths.config.clone(),
            paths.state.clone(),
            ManagedLlamaSettings::default(),
            std::env::current_exe().unwrap(),
        );
        let store = SettingsStore::open(&paths.config).unwrap();
        store.initialize(settings).unwrap();
        (
            Self {
                _root: root,
                paths,
                store,
            },
            plan,
        )
    }

    fn supervisor(
        &self,
        config: crate::ExecutionConfig,
    ) -> (Supervisor, tokio::task::JoinHandle<()>) {
        let paths = &self.paths;
        let store = &self.store;
        let (sender, mut jobs) = tokio::sync::mpsc::channel::<Job>(8);
        let worker = tokio::spawn(async move {
            let mut journal = quip_store::Store::in_memory().unwrap();
            while let Some(job) = jobs.recv().await {
                job(&mut journal);
            }
        });
        let initial = store.load().unwrap();
        let live = LiveSettings::new(SettingsBaseline::new(
            store.clone(),
            Some(initial.clone()),
            initial.settings.clone(),
        ));
        let supervisor = Supervisor::new(
            config,
            paths,
            JournalHandle::new(sender),
            Some(Arc::new(live)),
            false,
        )
        .unwrap();

        (supervisor, worker)
    }

    fn install(&self, model: &str) {
        let dir = self
            .store
            .load()
            .unwrap()
            .settings
            .model_storage
            .destination(&self.paths.config, model)
            .unwrap();
        llama_weights::sparse_verified_fixture(&self.paths.config, model, &dir);
    }
}

#[tokio::test]
async fn a_stopped_linux_engine_previews_both_models_and_checks_both_paths_before_removal() {
    let (fixture, plan) = Fixture::new();
    let paths = &fixture.paths;
    let store = &fixture.store;
    Directory::open(&paths.state)
        .unwrap()
        .unwrap()
        .write(INTENT_FILE, INHIBITED, || Ok(()))
        .unwrap();
    fixture.install(SECOND);
    let other = plan.replacing(FIRST, Some(SECOND)).unwrap().unwrap();
    for (plan, tokens) in [(&plan, 65_536), (&other, 131_072)] {
        let target = plan.probe_target().await.unwrap().0;
        let receipt = CapacityReceipt::new(target.profile, tokens, crate::now_ms(), "fixture");
        write_receipt(&paths.state, &receipt).unwrap();
    }
    let (mut controller, config) =
        EngineController::initialize(paths, Some(EnginePlan::Llama(plan)), None)
            .await
            .unwrap();
    let routes = controller.routes().unwrap();
    assert!(!routes.is_available());
    assert_eq!(routes.capacity().of(FIRST).0.limit, 65_536);
    assert_eq!(routes.capacity().of(SECOND).0.limit, 131_072);
    assert_eq!(routes.local_models().len(), 2);

    let service = ModelService::start(paths, ModelEnvironment::system()).await;
    let initial = store.load().unwrap();
    let (mut supervisor, worker) = fixture.supervisor(config.unwrap());

    let refused = controller
        .remove_model(
            paths,
            &service,
            Some(&mut supervisor),
            FIRST,
            Removal::Preview,
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Busy);
    let saved = store
        .set(&initial.stamp, "execution.model", Some(SECOND))
        .unwrap();
    let preview = controller
        .remove_model(
            paths,
            &service,
            Some(&mut supervisor),
            FIRST,
            Removal::Preview,
        )
        .await
        .unwrap();
    let ServerResult::Models(reply) = preview else {
        panic!("model reply")
    };
    let ModelReply::RemovalPreview(preview) = *reply else {
        panic!("removal preview")
    };
    let confirm = Removal::Confirm(preview.revision);
    assert!(!routes.is_available());
    assert!(!routes.take_reread());
    assert_eq!(routes.local_models().len(), 2);

    // An earlier preview cannot authorize removing today's default.
    let back = store
        .set(&saved.stamp, "execution.model", Some(FIRST))
        .unwrap();
    let refused = controller
        .remove_model(
            paths,
            &service,
            Some(&mut supervisor),
            FIRST,
            confirm.clone(),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Busy);
    let mut stamp = store
        .update(&back.stamp, saved.settings.clone())
        .unwrap()
        .stamp;
    for id in [FIRST, SECOND] {
        let mut moved = saved.settings.clone();
        moved
            .model_storage
            .locations
            .insert(id.into(), paths.config.join("elsewhere"));
        let changed = store.update(&stamp, moved).unwrap();
        let refused = controller
            .remove_model(
                paths,
                &service,
                Some(&mut supervisor),
                FIRST,
                confirm.clone(),
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::Busy);
        assert!(refused.message.contains(id), "{refused:?}");
        assert_eq!(routes.local_models().len(), 2);
        stamp = store
            .update(&changed.stamp, saved.settings.clone())
            .unwrap()
            .stamp;
    }
    controller
        .remove_model(paths, &service, Some(&mut supervisor), FIRST, confirm)
        .await
        .unwrap();
    controller.refresh_inventory(paths).await;
    assert_eq!(routes.local_models().len(), 1);
    assert_eq!(routes.local_models()[0].id, SECOND);
    assert_eq!(routes.capacity().of(SECOND).0.limit, 131_072);
    assert!(!routes.is_available());
    assert_eq!(routes.swap_check(), SwapCheck::None);
    service.shutdown().await;
    worker.abort();
}

#[tokio::test]
async fn an_added_linux_model_cannot_replace_a_working_primary_before_the_swap() {
    let (fixture, plan) = Fixture::new();
    let paths = &fixture.paths;
    let runtime = paths.state.join("runtime");
    Directory::create(&runtime).unwrap();
    let plan = plan.with_launch(Arc::new(move |config, others, _| {
        assert!(others.is_empty());
        Box::pin(launch_fixture_router(config, runtime.clone()))
    }));
    let (mut controller, _) =
        EngineController::initialize(paths, Some(EnginePlan::Llama(plan)), None)
            .await
            .unwrap();
    let routes = controller.routes().unwrap();
    assert_eq!(routes.local_models().len(), 1);
    fixture.install(SECOND);
    controller.refresh_inventory(paths).await;
    assert_eq!(routes.local_models().len(), 2);
    assert_eq!(routes.swap_check(), SwapCheck::Due);
    let managed = controller.managed.as_ref().unwrap();
    let refused = managed
        .replacement(FIRST, Some(SECOND), &Removal::Preview)
        .err()
        .unwrap();
    assert_eq!(refused.code, ErrorCode::Busy);
    assert!(!routes.take_reread());

    let service = ModelService::start(paths, ModelEnvironment::system()).await;
    let action = Removal::Direct { keep_files: true };
    controller
        .remove_model(paths, &service, None, SECOND, action)
        .await
        .unwrap();
    assert_eq!(routes.swap_check(), SwapCheck::None);
    assert_eq!(routes.local_models().len(), 1);
    assert_eq!(routes.local_models()[0].id, FIRST);
    assert!(routes.is_available());
    controller
        .command(paths, EngineCommand::Stop { force: true })
        .await
        .unwrap();
    service.shutdown().await;
}

#[tokio::test]
async fn a_running_linux_router_can_remove_its_original_model_and_restart_on_the_other() {
    replace_primary(false).await;
}

#[tokio::test]
async fn primary_removal_waits_for_the_catalog_after_a_small_chat() {
    tokio::time::timeout(std::time::Duration::from_secs(30), replace_primary(true))
        .await
        .unwrap();
}

async fn replace_primary(small: bool) {
    use crate::engine::llama::tests::linux::launch_fixture_worker;

    let (fixture, plan) = Fixture::new();
    let paths = &fixture.paths;
    fixture.install(SECOND);
    let plan = if small { plan.with_cold_pair() } else { plan };
    let other = plan.replacing(FIRST, Some(SECOND)).unwrap().unwrap();
    let target = other.probe_target().await.unwrap().0.profile;
    let profile = target.digest();
    let receipt = CapacityReceipt::new(target, 131_072, crate::now_ms(), "fixture");
    write_receipt(&paths.state, &receipt).unwrap();
    let state = paths.state.clone();
    let plan = plan.with_worker_launch(Arc::new(move |config, others, stores, layout| {
        let runtime = state.join(format!("runtime-{}", quip_types::CommandId::new()));
        Directory::create(&runtime).unwrap();
        let slot = (small && others.is_empty()).then(|| {
            (
                config.working_directory.join("fixed-slot"),
                config.context_tokens,
            )
        });
        Box::pin(async move {
            let engine = launch_fixture_worker(config, others, stores, runtime, layout).await?;
            // The single-model test child otherwise keeps sleeping
            // after router exit. Give it the router-owned slot pipe.
            if let Some((path, tokens)) = slot {
                std::fs::write(path, tokens.to_string()).unwrap();
            }
            Ok(engine)
        })
    }));
    let (mut controller, config) =
        EngineController::initialize(paths, Some(EnginePlan::Llama(plan)), None)
            .await
            .unwrap();
    let routes = controller.routes().unwrap();
    let (mut supervisor, worker) = fixture.supervisor(config.unwrap());
    let service = ModelService::start(paths, ModelEnvironment::system()).await;
    let session = SessionId::new();
    let dispatch = async |id: &str| {
        let route = routes
            .route_model(session, None, false, id, None)
            .await
            .unwrap();
        assert_eq!(route.provider.model(), id);
        let gate = route.gate.as_ref().unwrap();
        let _lease = gate.acquire().unwrap();
        // The split fixture owns a real admission lease but emits only
        // one mock CUDA row. The single-device case covers dispatch.
        if small {
            assert!(!routes.small_worker());
            assert_eq!(route.context_tokens, Some(131_072));
            return;
        }
        tokio::time::timeout(std::time::Duration::from_secs(15), gate.check_dispatch())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(routes.resident().as_deref(), Some(id));
    };
    if small {
        let route = tokio::spawn({
            let routes = routes.clone();
            async move {
                routes
                    .route_model(session, None, false, FIRST, Some(131_072))
                    .await
                    .unwrap()
            }
        });
        routes.wanted().await;
        assert_eq!(routes.swap_check(), SwapCheck::Due);
        controller.begin_swap();
        controller.swap_inventory(paths).await.unwrap();
        controller.ended_swap();
        let assignment = route.await.unwrap();
        assert_eq!(assignment.context_tokens, Some(131_072));
        assert!(routes.small_worker());
        assert!(routes.probe_conflict().is_none());
        {
            let gate = assignment.gate.as_ref().unwrap();
            let _lease = gate.acquire().unwrap();
            gate.check_dispatch().await.unwrap();
            assert_eq!(routes.resident().as_deref(), Some(FIRST));
        }
        drop(assignment);
    } else {
        dispatch(FIRST).await;
    }
    let current = fixture.store.load().unwrap();
    fixture
        .store
        .set(&current.stamp, "execution.model", Some(SECOND))
        .unwrap();
    if small {
        for _ in 0..2 {
            let error = controller
                .remove_model(
                    paths,
                    &service,
                    Some(&mut supervisor),
                    FIRST,
                    Removal::Direct { keep_files: true },
                )
                .await
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::Busy);
            assert_eq!(routes.local_models().len(), 2);
        }
        assert_eq!(routes.swap_check(), SwapCheck::Due);
        controller.begin_swap();
        controller.swap_inventory(paths).await.unwrap();
        controller.ended_swap();
    }
    let reply = controller
        .remove_model(
            paths,
            &service,
            Some(&mut supervisor),
            FIRST,
            Removal::Direct { keep_files: true },
        )
        .await
        .unwrap();
    assert!(
        matches!(reply, ServerResult::Models(result) if matches!(*result, ModelReply::Removed {..}))
    );
    assert_eq!(routes.local_models().len(), 1);
    assert_eq!(routes.local_models()[0].id, SECOND);
    let rollback = routes.gpus.ordinary().unwrap();
    assert_eq!(rollback.profile.as_deref(), Some(profile.as_str()));
    assert_eq!(rollback.limit, Some(131_072));
    assert!(!routes.offers_full_window(FIRST));
    dispatch(SECOND).await;
    controller
        .command(paths, EngineCommand::Restart { force: false })
        .await
        .unwrap();
    assert!(routes.capacity().is_configured(SECOND));
    assert!(!routes.capacity().serves(FIRST));
    assert_eq!(routes.capacity().of(SECOND).0.limit, 131_072);
    dispatch(SECOND).await;
    controller
        .command(paths, EngineCommand::Stop { force: true })
        .await
        .unwrap();
    service.shutdown().await;
    worker.abort();
}
