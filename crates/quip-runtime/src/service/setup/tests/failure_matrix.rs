//! Drop just the setup future at each durable boundary. The manager, daemon
//! and settings store survive, as they would after losing the setup client.
use super::*;
use crate::service::update::tests::{BEFORE, CANDIDATE};
use quip_types::fault::{Action, Errno, FaultPlan};
use std::time::Duration;

const ACTIVATION: [&str; 6] = [
    "saved",
    "stopped",
    "settings_applied",
    "installed",
    "started",
    "ready",
];

enum Outcome<'a> {
    Original,
    Restored,
    Applied(&'a SettingsSnapshot),
}

struct Setup {
    fixture: Fixture,
    store: SettingsStore,
    before: Manifest,
    original: DaemonIdentity,
    initial: SettingsSnapshot,
    desired: Settings,
}

impl Setup {
    async fn new() -> Self {
        Self::configured(Settings::from_toml(SETTINGS).unwrap()).await
    }

    async fn configured(settings: Settings) -> Self {
        let fixture = Fixture::new(false).await;
        let store = SettingsStore::open(&fixture.daemon.layout.identity.config).unwrap();
        let initial = store.initialize(settings).unwrap();
        fixture.daemon.state.lock().unwrap().record_applied = true;
        let original = fixture.manager.start().await.unwrap().daemon.unwrap();
        let before = fixture.manifest();
        fixture.add_candidate();
        let mut desired = initial.settings.clone();
        desired.auto_update = !desired.auto_update;
        Self {
            fixture,
            store,
            before,
            original,
            initial,
            desired,
        }
    }

    fn layout(&self) -> &Layout {
        &self.fixture.daemon.layout
    }

    fn prepared(&self) -> SettingsSnapshot {
        let lock = self.store.lock_activation().unwrap();
        let current = self.store.load().unwrap();
        let prepared = lock
            .prepare(Some(&current.stamp), self.desired.clone())
            .unwrap();
        lock.desired_snapshot(&prepared).unwrap()
    }

    async fn interrupt(
        &self,
        point: &str,
        step: &str,
        operation: impl Future<Output = ServiceResult<ServiceStatus>>,
    ) {
        let directory = &self.layout().identity.state;
        let restoring = point == "setup.restore";
        let mut plan = FaultPlan::new();
        if restoring {
            plan = plan
                .at("setup.activate/started", Action::Error(Errno::Eio))
                .scoped(directory);
        }
        let guard = plan
            .at(&format!("{point}/{step}"), Action::Hang)
            .scoped(directory)
            .install();
        tokio::select! {
            result = operation => panic!("{point}/{step} was not reached: {result:?}"),
            () = async {
                while guard.hits(point) == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            } => {}
            () = tokio::time::sleep(Duration::from_secs(10)) => panic!("timed out at {point}/{step}"),
        }
        drop(guard);
        let pending = ownership::read_setup(self.layout()).unwrap().unwrap();
        assert_eq!(pending.restoring, restoring, "{point}/{step}");
        assert_eq!(pending.before.as_ref(), Some(&self.before));
        assert_eq!(pending.daemon_before.as_ref(), Some(&self.original));
    }

    async fn recover(&self) {
        self.fixture.manager.recover_setup().await.unwrap();
        assert!(ownership::read_setup(self.layout()).unwrap().is_none());
        self.fixture.manager.recover_setup().await.unwrap();
    }

    async fn verify(&self, expected: Outcome<'_>, starts: &[&[u8]]) {
        let layout = self.layout();
        assert!(ownership::read_setup(layout).unwrap().is_none());
        let status = self.fixture.manager.status().await.unwrap();
        assert_eq!(status.pending, None);
        assert!(status.installed && status.enabled && !status.inhibited);
        let daemon = status.daemon.unwrap();
        let manifest = self.fixture.manifest();
        assert_eq!(status.generation, manifest.generation);
        assert_eq!(daemon.executable, manifest.current.executable);
        assert_eq!(
            fs::read_to_string(&layout.identity.registration).unwrap(),
            manifest.current.contents
        );
        let saved = self.store.load().unwrap();
        if let Outcome::Applied(target) = expected {
            assert_eq!(saved.toml, target.toml);
            assert_eq!(saved.stamp, target.stamp);
            assert_eq!(manifest.generation, self.before.generation + 1);
            assert_eq!(fs::read(&daemon.executable).unwrap(), CANDIDATE);
            assert_eq!(
                manifest.current.contents,
                self.fixture
                    .manager
                    .replacement_contents(layout, &daemon.executable, &self.before.current)
                    .unwrap()
            );
            assert_eq!(
                manifest.previous.unwrap().executable,
                self.before.current.executable
            );
        } else {
            assert_eq!(manifest, self.before);
            if matches!(expected, Outcome::Restored) {
                // A published edit is reversed with a fresh revision even
                // when recovery runs after the reverse write already landed.
                assert_eq!(saved.stamp.revision, self.initial.stamp.revision + 2);
                assert_eq!(
                    saved.toml,
                    self.initial
                        .toml
                        .replacen("revision = 0", "revision = 2", 1)
                );
            } else {
                assert_eq!(saved.toml, self.initial.toml);
                assert_eq!(saved.stamp, self.initial.stamp);
            }
        }
        let applied = self
            .store
            .load_applied(&layout.identity.state)
            .unwrap()
            .unwrap();
        assert_eq!(applied.daemon, daemon);
        assert_eq!(applied.captured, Some(saved.stamp));
        assert!(!applied.has_overrides);
        assert_eq!(self.fixture.daemon.state.lock().unwrap().starts(), starts);
    }

    async fn retry(&self, starts: &[&[u8]]) {
        let manager = &self.fixture.manager;
        let current = self.store.load().unwrap();
        if current.stamp != self.initial.stamp {
            // Compare-and-swap must reject the stamp from before a rollback.
            assert!(matches!(
                manager
                    .activate_setup(Some(&self.initial.stamp), self.desired.clone())
                    .await,
                Err(ServiceError::Invalid(_))
            ));
        }
        let prepared = self.prepared();
        assert_eq!(prepared.stamp.revision, current.stamp.revision + 1);
        manager
            .activate_setup(Some(&current.stamp), self.desired.clone())
            .await
            .unwrap();
        let mut starts = starts.to_vec();
        starts.push(CANDIDATE);
        self.no_op(&prepared, &starts).await;
    }

    async fn no_op(&self, target: &SettingsSnapshot, starts: &[&[u8]]) {
        let manager = &self.fixture.manager;
        let before = manager.status().await.unwrap().daemon;
        let repeated = manager
            .activate_setup(Some(&target.stamp), target.settings.clone())
            .await
            .unwrap();
        assert_eq!(repeated.daemon, before);
        self.verify(Outcome::Applied(target), starts).await;
    }

    async fn activate(&self) -> ServiceResult<ServiceStatus> {
        self.fixture
            .manager
            .activate_setup(Some(&self.initial.stamp), self.desired.clone())
            .await
    }
}

#[tokio::test]
async fn interrupted_activation_recovers_at_every_step() {
    for step in ACTIVATION {
        let setup = Setup::new().await;
        let target = setup.prepared();
        setup
            .interrupt("setup.activate", step, setup.activate())
            .await;
        setup.recover().await;
        if matches!(step, "started" | "ready") {
            setup.no_op(&target, &[BEFORE, CANDIDATE]).await;
        } else {
            let starts: &[&[u8]] = if step == "saved" {
                &[BEFORE]
            } else {
                &[BEFORE, BEFORE]
            };
            let end = match step {
                "saved" | "stopped" => Outcome::Original,
                _ => Outcome::Restored,
            };
            setup.verify(end, starts).await;
            setup.retry(starts).await;
        }
    }
}

#[tokio::test]
async fn interrupted_restore_finishes_the_rollback() {
    for step in [
        "marked",
        "stopped",
        "settings_restored",
        "install_restored",
        "started",
    ] {
        let setup = Setup::new().await;
        setup
            .interrupt("setup.restore", step, setup.activate())
            .await;
        setup.recover().await;
        let starts = &[BEFORE, CANDIDATE, BEFORE];
        setup.verify(Outcome::Restored, starts).await;
        setup.retry(starts).await;
    }
}

#[tokio::test]
async fn interrupted_restore_before_the_edit_keeps_the_restarted_daemon() {
    let setup = Setup::new().await;
    // Fail before the default started fault, with the document unchanged.
    let failure = FaultPlan::new()
        .at("setup.activate/stopped", Action::Error(Errno::Eio))
        .scoped(&setup.layout().identity.state)
        .install();
    setup
        .interrupt("setup.restore", "started", setup.activate())
        .await;
    drop(failure);
    setup.recover().await;
    setup.verify(Outcome::Original, &[BEFORE, BEFORE]).await;
}

#[tokio::test]
async fn failed_readiness_restores_the_previous_generation() {
    let setup = Setup::new().await;
    setup
        .fixture
        .daemon
        .state
        .lock()
        .unwrap()
        .withhold_next_applied = true;
    let error = setup.activate().await.unwrap_err();
    assert!(matches!(error, ServiceError::Lifecycle(_)), "{error}");
    let starts = &[BEFORE, CANDIDATE, BEFORE];
    setup.verify(Outcome::Restored, starts).await;
    setup.retry(starts).await;
}

#[tokio::test]
async fn settings_failure_reports_restoration_on_the_observed_executable() {
    for step in ACTIVATION {
        let mut setup = Setup::new().await;
        setup.fixture.manager.spec.executable = setup.original.executable.clone();
        let _guard = FaultPlan::new()
            .at(&format!("setup.activate/{step}"), Action::Error(Errno::Eio))
            .scoped(&setup.layout().identity.state)
            .install();
        let error = setup
            .fixture
            .manager
            .activate_settings(&setup.initial.stamp, setup.desired.clone(), &setup.original)
            .await
            .unwrap_err();
        assert!(
            matches!(error, ServiceError::SettingsRestored(_)),
            "{step}: {error}"
        );
        let (result, count) = match step {
            "saved" => (Outcome::Original, 1),
            "stopped" => (Outcome::Original, 2),
            "settings_applied" | "installed" => (Outcome::Restored, 2),
            _ => (Outcome::Restored, 3),
        };
        setup.verify(result, &[BEFORE; 3][..count]).await;
    }

    // The CUDA companion changes neither the Quip binary nor the settings
    // stamp. The original daemon cannot prove the new server is ready.
    use crate::engine::linux_provision::{Build, ENVIRONMENTS, staged_fixture};
    for step in [
        "saved",
        "settings_applied",
        "started",
        "failed",
        "complete",
        "damaged",
    ] {
        let mut setup = Setup::configured(Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(Default::default()),
            ..Settings::default()
        })
        .await;
        setup.fixture.manager.spec.executable = setup.original.executable.clone();
        let state = &setup.layout().identity.state;
        let root = state.join(ENVIRONMENTS);
        let upgrade = staged_fixture(state);
        let previous = Build::B13085.installed(&root).unwrap().unwrap();
        let operation =
            setup
                .fixture
                .manager
                .activate_linux_upgrade(&setup.initial, &setup.original, upgrade);
        match step {
            "damaged" => {
                setup
                    .interrupt("setup.activate", "started", operation)
                    .await;
                let candidate = Build::B13805.installed(&root).unwrap().unwrap();
                std::fs::remove_file(candidate.executable()).unwrap();
                setup.recover().await;
            }
            "complete" => {
                operation.await.unwrap();
            }
            "failed" => {
                setup
                    .fixture
                    .daemon
                    .state
                    .lock()
                    .unwrap()
                    .withhold_next_applied = true;
                assert!(matches!(
                    operation.await,
                    Err(ServiceError::SettingsRestored(_))
                ));
            }
            _ => {
                setup.interrupt("setup.activate", step, operation).await;
                setup.recover().await;
            }
        }
        let applied = matches!(step, "started" | "complete");
        assert_eq!(Build::B13805.installed(&root).unwrap().is_some(), applied);
        assert_eq!(Build::B13085.installed(&root).unwrap(), Some(previous));
        assert_eq!(setup.store.load().unwrap().toml, setup.initial.toml);
        if applied {
            let daemon = setup
                .fixture
                .manager
                .status()
                .await
                .unwrap()
                .daemon
                .unwrap();
            assert_ne!(daemon.instance_id, setup.original.instance_id);
            assert_eq!(daemon.executable, setup.original.executable);
        } else {
            let count = match step {
                "saved" => 1,
                "failed" | "damaged" => 3,
                _ => 2,
            };
            setup.verify(Outcome::Original, &[BEFORE; 3][..count]).await;
        }
    }
}

#[tokio::test]
async fn settings_restore_checks_the_applied_stamp_and_instance_even_on_the_same_binary() {
    for (step, stale) in [("marked", false), ("started", false), ("started", true)] {
        let mut setup = Setup::new().await;
        setup.fixture.manager.spec.executable = setup.original.executable.clone();
        let operation = setup.fixture.manager.activate_settings(
            &setup.initial.stamp,
            setup.desired.clone(),
            &setup.original,
        );
        setup.interrupt("setup.restore", step, operation).await;
        assert_eq!(setup.fixture.manifest(), setup.before);
        if stale {
            // Even a matching restored stamp does not identify the live daemon.
            let saved = setup.store.load().unwrap();
            setup
                .store
                .record_applied(
                    &setup.layout().identity.state,
                    Some(&saved),
                    &saved.settings,
                    &setup.original,
                    crate::now_ms(),
                )
                .unwrap();
        }
        setup.recover().await;
        let count = if stale { 4 } else { 3 };
        setup.verify(Outcome::Restored, &[BEFORE; 4][..count]).await;
    }
}

#[tokio::test]
async fn interrupted_cutover_preserves_the_previous_launch_agent() {
    use crate::settings::ManagedOmlxSettings;

    for (point, step) in [
        ("setup.activate", "legacy_parked"),
        ("setup.activate", "cutover_committed"),
        ("setup.restore", "legacy_restored"),
        ("setup.restore", "started"),
    ] {
        let mut setup = Setup::new().await;
        let layout = &setup.fixture.daemon.layout;
        let (_source, runtime, label) = legacy::setup_fixture(&layout.identity.home);
        setup.fixture.daemon.state.lock().unwrap().legacy = Some((label, true));
        let mut managed = ManagedOmlxSettings::new("/fixture/python".into());
        managed.port = Some(PORT);
        setup.desired.execution = ExecutionSettings::ManagedOmlx(managed);
        let manager = &setup.fixture.manager;
        let mut target = setup.prepared();
        let cutover =
            |stamp, settings| manager.activate_setup_cutover(Some(stamp), settings, &runtime);
        let operation = cutover(&setup.initial.stamp, setup.desired.clone());
        legacy::TEST_PORT
            .scope(0, setup.interrupt(point, step, operation))
            .await;
        setup.recover().await;
        let enabled = || setup.fixture.daemon.state.lock().unwrap().legacy.unwrap().1;
        let mut starts = vec![BEFORE];
        if step != "cutover_committed" {
            assert!(enabled());
            assert!(ownership::read_cutover(layout).unwrap().is_none());
            if point == "setup.restore" {
                starts.push(CANDIDATE);
            }
            starts.push(BEFORE);
            let end = if point == "setup.restore" {
                Outcome::Restored
            } else {
                Outcome::Original
            };
            setup.verify(end, &starts).await;
            let saved = setup.store.load().unwrap();
            target = setup.prepared();
            legacy::TEST_PORT
                .scope(0, cutover(&saved.stamp, setup.desired.clone()))
                .await
                .unwrap();
        }
        starts.push(CANDIDATE);
        setup.no_op(&target, &starts).await;
        assert!(!enabled());
        assert!(
            manager
                .check_active_cutover(layout, Some(&runtime))
                .await
                .unwrap()
        );
        let rollback = manager.rollback_legacy_cutover().await.unwrap();
        assert!(rollback.restored_previous_setup && rollback.quip.inhibited);
        assert!(enabled());
        assert!(cutover::was_rolled_back(layout).unwrap());
    }
}
