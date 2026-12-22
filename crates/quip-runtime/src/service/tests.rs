use super::*;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

#[derive(Default)]
struct FakeLaunchd {
    mutations: Mutex<Vec<String>>,
    scheduled: Mutex<Vec<String>>,
    live: Mutex<Option<(PathBuf, DaemonIdentity)>>,
}

impl CommandRunner for FakeLaunchd {
    fn run(&self, command: ManagerCommand) -> CommandFuture<'_> {
        Box::pin(async move {
            let mut output = CommandOutput {
                code: Some(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            };
            let name = command.arguments[0].to_str().unwrap();
            match name {
                "print-disabled" => {
                    output.stdout = b"disabled services = {\n}\n".to_vec();
                }
                "print" => {
                    if let Some(snapshot) = self.scheduled.lock().unwrap().pop() {
                        output.stdout = snapshot.into_bytes();
                    } else if let Some((registration, identity)) =
                        self.live.lock().unwrap().as_ref()
                    {
                        output.stdout = format!(
                            "\tpath = {}\n\tstate = running\n\tprogram = {}\n\tpid = {}\n",
                            registration.display(),
                            identity.executable.display(),
                            identity.pid
                        )
                        .into_bytes();
                    } else {
                        let target = command.arguments[1].to_str().unwrap();
                        let label = target.rsplit('/').next().unwrap();
                        output.code = Some(113);
                        output.stderr =
                            format!("Could not find service \"{label}\"\n").into_bytes();
                    }
                }
                "disable" | "enable" => self.mutations.lock().unwrap().push(name.into()),
                _ => panic!("unexpected manager operation {name}"),
            }
            Ok(output)
        })
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    runner: Arc<FakeLaunchd>,
    manager: ServiceManager,
    layout: Layout,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let paths = RuntimePaths::new(home.join("state"), home.join("config")).unwrap();
        let source = home.join("test executable");
        fs::write(&source, b"fixture executable one").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o700)).unwrap();
        let runner = Arc::new(FakeLaunchd::default());
        let manager = ServiceManager::new(
            ServiceSpec {
                platform: ServicePlatform::Launchd,
                executable: source,
                home: home.to_owned(),
                paths,
                uid: rustix::process::geteuid().as_raw(),
            },
            runner.clone(),
        )
        .unwrap();
        let layout = ownership::paths(&manager.spec, true).unwrap();
        Self {
            _root: root,
            runner,
            manager,
            layout,
        }
    }

    fn pending_install(&self, previous: Option<Registration>) -> Manifest {
        let executable =
            ownership::stage_executable(&self.layout, &self.manager.spec.executable).unwrap();
        let contents = ServiceManager::render_for(
            self.manager.spec.platform,
            &self.layout,
            &executable,
            false,
        )
        .unwrap();
        let manifest = Manifest {
            application: self.layout.name.as_str().into(),
            version: 1,
            drained_generation: None,
            identity: self.layout.identity.clone(),
            generation: if previous.is_some() { 2 } else { 1 },
            previous,
            current: Registration {
                executable,
                digest: ownership::hash(contents.as_bytes()),
                contents,
                installed: true,
                enabled: false,
                inhibited: true,
            },
            pending: Some("installing".into()),
            shutdown_ticket: None,
            operation_before: None,
        };
        ownership::save(&self.layout, &manifest).unwrap();
        manifest
    }
}

fn scheduled(fixture: &Fixture, code: &str) -> String {
    let owner = ownership::read(&fixture.layout).unwrap().unwrap();
    format!(
        "\tpath = {}\n\tstate = spawn scheduled\n\tprogram = {}\n\t\tlast exit code = 73\n\tlast exit code = {code}\n",
        fixture.layout.identity.registration.display(),
        owner.current.executable.display()
    )
}

#[tokio::test]
async fn launchd_can_disable_before_the_process_state_settles() {
    let fixture = Fixture::new();
    fixture.manager.install().await.unwrap();
    fixture.runner.mutations.lock().unwrap().clear();
    fixture
        .runner
        .scheduled
        .lock()
        .unwrap()
        .push(scheduled(&fixture, "1"));
    fixture
        .manager
        .disable_manager(&fixture.layout)
        .await
        .unwrap();
    assert_eq!(*fixture.runner.mutations.lock().unwrap(), ["disable"]);
    assert_eq!(fixture.runner.scheduled.lock().unwrap().len(), 1);
    assert_eq!(
        fixture.manager.status().await.unwrap().manager_state,
        ManagerState::Unloaded
    );
}

#[tokio::test]
async fn launchd_status_rechecks_a_brief_transition_without_mutating_the_service() {
    let fixture = Fixture::new();
    fixture.manager.install().await.unwrap();
    fixture.runner.mutations.lock().unwrap().clear();
    fixture
        .runner
        .scheduled
        .lock()
        .unwrap()
        .push(scheduled(&fixture, "1"));
    let status = fixture.manager.status().await.unwrap();
    assert_eq!(status.manager_state, ManagerState::Unloaded);
    assert!(fixture.runner.mutations.lock().unwrap().is_empty());
}

#[tokio::test]
async fn launchd_retry_reports_the_last_exit_and_private_log_path_without_reading_it() {
    let mut fixture = Fixture::new();
    fixture.manager.install().await.unwrap();
    // On macOS the system temporary directory already has an alias.
    // Exercise that difference on every host, including Linux.
    let alias = fixture._root.path().join("alias");
    std::os::unix::fs::symlink(".", &alias).unwrap();
    fixture.manager.spec.paths.state = alias.join("state");
    assert_ne!(
        fixture.manager.spec.paths.state,
        fixture.layout.identity.state
    );
    fixture.runner.mutations.lock().unwrap().clear();
    let snapshot = scheduled(&fixture, "78");
    *fixture.runner.scheduled.lock().unwrap() = vec![snapshot; 5];
    let error = fixture.manager.status().await.unwrap_err();
    let ServiceError::ManagerTransition(message) = error else {
        panic!("expected a transition");
    };
    assert!(message.contains("exited with code 78"), "{message}");
    assert!(
        message.contains(fixture.layout.stderr.to_str().unwrap()),
        "{message}"
    );
    assert_eq!(fixture.runner.scheduled.lock().unwrap().len(), 1);
    assert!(fixture.runner.mutations.lock().unwrap().is_empty());
}

#[tokio::test]
async fn first_install_can_roll_back_before_publication_or_after_removal() {
    for phase in ["installing", "rolling_back"] {
        let fixture = Fixture::new();
        let mut manifest = fixture.pending_install(None);
        manifest.pending = Some(phase.into());
        ownership::save(&fixture.layout, &manifest).unwrap();
        let status = fixture.manager.status().await.unwrap();
        assert!(!status.installed);
        assert_eq!(status.pending.as_deref(), Some(phase));
        assert!(!fixture.manager.rollback().await.unwrap().installed);
        assert!(ownership::read(&fixture.layout).unwrap().is_none());
        assert!(!fixture.layout.identity.registration.exists());
        assert!(fixture.runner.mutations.lock().unwrap().is_empty());
        assert!(fixture.layout.identity.state.join("binding.json").exists());
    }
}

#[tokio::test]
async fn rollback_restores_the_previous_generation_at_both_publication_points() {
    for published in [false, true] {
        let fixture = Fixture::new();
        fixture.manager.install().await.unwrap();
        let previous = ownership::read(&fixture.layout).unwrap().unwrap().current;
        assert_ne!(previous.executable, fixture.manager.spec.executable);
        fs::write(&fixture.manager.spec.executable, b"fixture executable two").unwrap();
        let attempted = fixture.pending_install(Some(previous.clone()));
        assert_ne!(attempted.current.executable, previous.executable);
        if published {
            ownership::activate_file(&fixture.layout, &attempted.current, false).unwrap();
        }
        let status = fixture.manager.rollback().await.unwrap();
        assert!(status.installed);
        assert!(status.inhibited);
        let restored = ownership::read(&fixture.layout).unwrap().unwrap();
        assert_eq!(restored.current, previous);
        ownership::check_registration(&fixture.layout, &restored).unwrap();
        assert_eq!(
            fs::read(&previous.executable).unwrap(),
            b"fixture executable one"
        );
    }
}

#[tokio::test]
async fn first_install_rollback_rejects_an_unowned_registration_before_manager_changes() {
    let fixture = Fixture::new();
    fixture.pending_install(None);
    let file = &fixture.layout.identity.registration;
    fs::write(file, b"unowned").unwrap();
    fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(matches!(
        fixture.manager.rollback().await,
        Err(ServiceError::Ownership(_))
    ));
    assert_eq!(fs::read(file).unwrap(), b"unowned");
    assert!(fixture.runner.mutations.lock().unwrap().is_empty());
}

struct InterruptedCommit {
    manager: Arc<FakeLaunchd>,
    status: LifecycleStatus,
    committed: AtomicBool,
    commit_calls: AtomicUsize,
}

impl LifecycleControl for InterruptedCommit {
    fn inspect(&self) -> LifecycleFuture<'_, Option<LifecycleStatus>> {
        Box::pin(async {
            Ok((!self.committed.load(Ordering::SeqCst)).then(|| self.status.clone()))
        })
    }

    fn prepare<'a>(&'a self, ticket: &'a ShutdownTicket) -> LifecycleFuture<'a, LifecycleStatus> {
        Box::pin(async move {
            assert_eq!(&self.status.operation.as_ref().unwrap().ticket, ticket);
            Ok(self.status.clone())
        })
    }

    fn commit<'a>(&'a self, ticket: &'a ShutdownTicket) -> LifecycleFuture<'a, LifecycleStatus> {
        Box::pin(async move {
            assert_eq!(&self.status.operation.as_ref().unwrap().ticket, ticket);
            self.commit_calls.fetch_add(1, Ordering::SeqCst);
            self.committed.store(true, Ordering::SeqCst);
            *self.manager.live.lock().unwrap() = None;
            Err(ServiceError::Lifecycle("commit reply was lost".into()))
        })
    }

    fn abort<'a>(&'a self, _: &'a ShutdownTicket) -> LifecycleFuture<'a, LifecycleStatus> {
        Box::pin(async { panic!("ambiguous commit must not be aborted") })
    }

    fn receipt<'a>(
        &'a self,
        ticket: &'a ShutdownTicket,
    ) -> LifecycleFuture<'a, Option<ShutdownOperation>> {
        Box::pin(async move {
            let mut ticket = ticket.clone();
            if !self.committed.load(Ordering::SeqCst) {
                // A stopped receipt with a different ticket is never sufficient.
                ticket.operation_id = CommandId::new();
            }
            Ok(Some(ShutdownOperation {
                ticket,
                phase: ShutdownPhase::Stopped,
                reason: None,
            }))
        })
    }
}

#[tokio::test]
async fn uncertain_commit_retries_the_exact_ticket_and_waits_for_its_receipt() {
    let mut fixture = Fixture::new();
    fixture.manager.install().await.unwrap();
    let mut manifest = ownership::read(&fixture.layout).unwrap().unwrap();
    let identity = DaemonIdentity {
        instance_id: CommandId::new(),
        pid: 1234,
        state_dir: fixture.layout.identity.state.clone(),
        config_dir: fixture.layout.identity.config.clone(),
        executable: manifest.current.executable.clone(),
        service_id: Some(fixture.layout.identity.service_id.clone()),
    };
    let ticket = ShutdownTicket {
        instance_id: identity.instance_id,
        operation_id: CommandId::new(),
        generation: 0,
        force: true,
    };
    manifest.pending = Some("committing_stop".into());
    manifest.shutdown_ticket = Some(ticket.clone());
    manifest.operation_before = Some(Registration {
        enabled: true,
        inhibited: false,
        ..manifest.current.clone()
    });
    ownership::save(&fixture.layout, &manifest).unwrap();
    *fixture.runner.live.lock().unwrap() = Some((
        fixture.layout.identity.registration.clone(),
        identity.clone(),
    ));
    let lifecycle = Arc::new(InterruptedCommit {
        manager: fixture.runner.clone(),
        status: LifecycleStatus {
            identity,
            generation: 1,
            admission_open: false,
            operation: Some(ShutdownOperation {
                ticket,
                phase: ShutdownPhase::Failed,
                reason: Some("receipt sync was interrupted".into()),
            }),
            settings: None,
            goals_paused_at_startup: 0,
            update_busy: false,
        },
        committed: AtomicBool::new(false),
        commit_calls: AtomicUsize::new(0),
    });
    fixture.manager = fixture.manager.with_lifecycle(lifecycle.clone());
    let status = fixture.manager.stop(false).await.unwrap();
    assert!(status.inhibited);
    assert_eq!(status.pending, None);
    assert_eq!(status.manager_state, ManagerState::Unloaded);
    assert_eq!(lifecycle.commit_calls.load(Ordering::SeqCst), 1);
    let restored = ownership::read(&fixture.layout).unwrap().unwrap();
    assert!(restored.shutdown_ticket.is_none());
    assert!(restored.operation_before.is_none());
}

/// Refuses every ordinary stop with the given reason, then reopens admission.
struct RefusingStop {
    status: LifecycleStatus,
    reason: String,
}

impl RefusingStop {
    fn status(&self, ticket: &ShutdownTicket, phase: ShutdownPhase) -> LifecycleStatus {
        LifecycleStatus {
            operation: Some(ShutdownOperation {
                ticket: ticket.clone(),
                phase,
                reason: (phase == ShutdownPhase::Refused).then(|| self.reason.clone()),
            }),
            ..self.status.clone()
        }
    }
}

impl LifecycleControl for RefusingStop {
    fn inspect(&self) -> LifecycleFuture<'_, Option<LifecycleStatus>> {
        Box::pin(async { Ok(Some(self.status.clone())) })
    }

    fn prepare<'a>(&'a self, ticket: &'a ShutdownTicket) -> LifecycleFuture<'a, LifecycleStatus> {
        Box::pin(async move { Ok(self.status(ticket, ShutdownPhase::Refused)) })
    }

    fn commit<'a>(&'a self, _: &'a ShutdownTicket) -> LifecycleFuture<'a, LifecycleStatus> {
        Box::pin(async { panic!("a refused stop must not commit") })
    }

    fn abort<'a>(&'a self, ticket: &'a ShutdownTicket) -> LifecycleFuture<'a, LifecycleStatus> {
        Box::pin(async move { Ok(self.status(ticket, ShutdownPhase::Aborted)) })
    }

    fn receipt<'a>(
        &'a self,
        _: &'a ShutdownTicket,
    ) -> LifecycleFuture<'a, Option<ShutdownOperation>> {
        Box::pin(async { Ok(None) })
    }
}

#[tokio::test]
async fn a_refused_stop_identifies_background_jobs_or_a_turn_waiting_for_the_gpu() {
    let wait = "GPU has 1,100 MiB free; the 184,320-token context needs 23,968 MiB.";
    for (reason, expected) in [
        (
            format!("{}{wait}", crate::lifecycle::GPU_WAIT_REFUSAL),
            format!(
                "active work prevents ordinary stop; a turn is waiting for the GPU: {wait} Cancel \
                 that turn, or use --force to pause it."
            ),
        ),
        (
            crate::lifecycle::JOB_REFUSAL.into(),
            "background jobs are running. Wait for them to finish or check /jobs. Using --force can interrupt them.".into(),
        ),
        (
            "active or queued work prevents ordinary stop; use force to pause it".into(),
            "active work prevents ordinary stop; use --force to pause it".into(),
        ),
    ] {
        let mut fixture = Fixture::new();
        fixture.manager.install().await.unwrap();
        let manifest = ownership::read(&fixture.layout).unwrap().unwrap();
        let identity = DaemonIdentity {
            instance_id: CommandId::new(),
            pid: 1234,
            state_dir: fixture.layout.identity.state.clone(),
            config_dir: fixture.layout.identity.config.clone(),
            executable: manifest.current.executable.clone(),
            service_id: Some(fixture.layout.identity.service_id.clone()),
        };
        *fixture.runner.live.lock().unwrap() = Some((
            fixture.layout.identity.registration.clone(),
            identity.clone(),
        ));
        fixture.manager = fixture.manager.with_lifecycle(Arc::new(RefusingStop {
            status: LifecycleStatus {
                identity,
                generation: 0,
                admission_open: true,
                operation: None,
                settings: None,
                goals_paused_at_startup: 0,
                update_busy: false,
            },
            reason,
        }));
        match fixture.manager.stop(false).await {
            Err(ServiceError::Busy(message)) => assert_eq!(message, expected),
            other => panic!("the stop must be refused as busy, not {other:?}"),
        }
        let restored = ownership::read(&fixture.layout).unwrap().unwrap();
        assert_eq!(restored.current, manifest.current);
        assert!(restored.shutdown_ticket.is_none());
        assert_eq!(restored.pending, None);
    }
}

/// Answers only `loginctl show-user` and counts every command.
struct FakeLoginctl {
    reply: &'static str,
    calls: AtomicUsize,
}

impl CommandRunner for FakeLoginctl {
    fn run(&self, command: ManagerCommand) -> CommandFuture<'_> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(command.program, Path::new("/usr/bin/loginctl"));
        assert_eq!(command.arguments[0], "show-user");
        let stdout = self.reply.as_bytes().to_vec();
        Box::pin(async move {
            Ok(CommandOutput {
                code: Some(0),
                stdout,
                stderr: Vec::new(),
            })
        })
    }
}

#[tokio::test]
async fn setup_reads_systemd_lingering_and_never_queries_launchd() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let source = home.join("test executable");
    fs::write(&source, b"fixture executable").unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o700)).unwrap();
    for (platform, reply, expected, calls) in [
        (
            ServicePlatform::Systemd,
            "Linger=no\n",
            Some(Linger::Disabled),
            1,
        ),
        (
            ServicePlatform::Systemd,
            "Linger=yes\n",
            Some(Linger::Enabled),
            1,
        ),
        (ServicePlatform::Launchd, "Linger=no\n", None, 0),
    ] {
        let runner = Arc::new(FakeLoginctl {
            reply,
            calls: AtomicUsize::new(0),
        });
        let manager = ServiceManager::new(
            ServiceSpec {
                platform,
                executable: source.clone(),
                home: home.to_owned(),
                paths: RuntimePaths::new(home.join("state"), home.join("config")).unwrap(),
                uid: 1000,
            },
            runner.clone(),
        )
        .unwrap();
        assert_eq!(manager.linger().await, expected);
        assert_eq!(runner.calls.load(Ordering::SeqCst), calls);
    }
    assert!(
        Linger::Disabled
            .notice()
            .unwrap()
            .contains(ENABLE_LINGER_COMMAND)
    );
    assert_eq!(Linger::Enabled.notice(), None);
}

/// A daemon that refuses to stop for running work keeps the settings file
/// an activation was to replace byte for byte, so a settings save that wrote
/// agent permissions first finds its own revision when it retries the rest.
/// A revision other than the saved one is refused before any stop.
#[tokio::test]
async fn a_busy_daemon_leaves_the_settings_its_activation_would_replace() {
    use crate::settings::{Settings, SettingsStore};
    let fixture = update::tests::Fixture::new(true).await;
    let store = SettingsStore::open(&fixture.manager.spec.paths.config).unwrap();
    let saved = store.initialize(Settings::default()).unwrap();
    let daemon = fixture.manager.status().await.unwrap().daemon.unwrap();
    // The settings editor asks a manager for the running daemon's executable.
    let mut spec = fixture.manager.spec.clone();
    spec.executable = daemon.executable.clone();
    let manager = ServiceManager::new(spec, fixture.daemon.clone())
        .unwrap()
        .with_lifecycle(fixture.daemon.clone());
    fixture.daemon.state.lock().unwrap().busy = true;
    let mut desired = saved.settings.clone();
    desired.system_prompt = "Waits for the running work.".into();

    let mut stale = saved.stamp.clone();
    stale.revision += 1;
    assert!(matches!(
        manager
            .activate_settings(&stale, desired.clone(), &daemon)
            .await,
        Err(ServiceError::Invalid(_))
    ));
    assert!(matches!(
        manager
            .activate_settings(&saved.stamp, desired, &daemon)
            .await,
        Err(ServiceError::Busy(_))
    ));
    let after = store.load().unwrap();
    assert_eq!(after.stamp, saved.stamp);
    assert_eq!(after.toml, saved.toml);
    let status = manager.status().await.unwrap();
    assert_eq!(status.daemon, Some(daemon));
    assert!(status.pending.is_none());
}

#[tokio::test]
async fn launchd_preflight_waits_for_migrated_models_then_for_the_socket_without_mutations() {
    use crate::{paths::MODEL_VERIFICATION_LOCK, settings::filesystem::Directory};

    let fixture = Fixture::new();
    fixture.manager.install().await.unwrap();
    fixture.runner.mutations.lock().unwrap().clear();
    let mut owner = ownership::read(&fixture.layout).unwrap().unwrap();
    let waiting = format!(
        "\tpath = {}\n\tstate = running\n\tprogram = {}\n\tpid = 1234\n",
        fixture.layout.identity.registration.display(),
        owner.current.executable.display(),
    );
    let directory = Directory::open(&fixture.layout.identity.config)
        .unwrap()
        .unwrap();
    let lock = directory.try_lock(MODEL_VERIFICATION_LOCK).unwrap();
    let snapshot = |view: &str| {
        fixture
            .runner
            .scheduled
            .lock()
            .unwrap()
            .push(view.to_owned())
    };
    let started = tokio::time::Instant::now();
    let mut verification = crate::paths::VerificationWait::default();

    // An inhibited service gets no extension, even with a verifier.
    snapshot(&waiting);
    assert!(matches!(
        fixture
            .manager
            .status_once(&fixture.layout, started, &mut verification)
            .await,
        Err(ServiceError::Degraded(_))
    ));
    owner.current.enabled = true;
    owner.current.inhibited = false;
    ownership::save(&fixture.layout, &owner).unwrap();

    for view in [scheduled(&fixture, "1"), waiting.clone()] {
        snapshot(&view);
        assert!(
            fixture
                .manager
                .status_once(&fixture.layout, started, &mut verification)
                .await
                .unwrap()
                .is_none()
        );
        assert!(verification.active());
    }
    snapshot(&waiting.replace("state = running", "state = unexpected"));
    assert!(matches!(
        fixture
            .manager
            .status_once(&fixture.layout, started, &mut verification)
            .await,
        Err(ServiceError::Degraded(_))
    ));
    snapshot(&waiting.replace("path = ", "path = /foreign/"));
    assert!(matches!(
        fixture
            .manager
            .status_once(&fixture.layout, started, &mut verification)
            .await,
        Err(ServiceError::Ownership(_))
    ));
    drop(lock);
    snapshot(&waiting);
    assert!(
        fixture
            .manager
            .status_once(&fixture.layout, started, &mut verification)
            .await
            .unwrap()
            .is_none()
    );
    assert!(!verification.active());
    assert!(
        fixture
            .manager
            .status_once(&fixture.layout, started, &mut verification)
            .await
            .unwrap()
            .is_some()
    );
    // A start issued during verification waits through the handoff to
    // the socket without issuing a second launch.
    let notice = directory.try_lock(MODEL_VERIFICATION_LOCK).unwrap();
    snapshot(&waiting);
    fixture.manager.wait_for_model_startup().await.unwrap();
    assert!(fixture.runner.scheduled.lock().unwrap().is_empty());
    drop(notice);

    // A fresh command ignores the old, unlocked file.
    snapshot(&waiting);
    fixture.manager.wait_for_model_startup().await.unwrap();
    assert!(matches!(
        fixture.manager.status().await,
        Err(ServiceError::Degraded(_))
    ));
    assert!(fixture.runner.mutations.lock().unwrap().is_empty());
}

#[test]
fn startup_time_after_model_verification_is_finite_even_if_hashing_never_stops() {
    use crate::{paths::MODEL_VERIFICATION_LOCK, settings::filesystem::Directory};
    let fixture = Fixture::new();
    let paths = &fixture.manager.spec.paths;
    let directory = Directory::open(&fixture.layout.identity.config)
        .unwrap()
        .unwrap();
    let lock = directory.try_lock(MODEL_VERIFICATION_LOCK).unwrap();
    let mut wait = crate::paths::VerificationWait::default();
    let grace = lifecycle::OPERATION_TIMEOUT;
    let elapsed = Duration::from_secs(600);
    assert!(wait.extends(paths, elapsed, grace));
    assert!(!wait.extends(paths, elapsed + grace, grace));
    let mut wait = crate::paths::VerificationWait::default();
    assert!(wait.extends(paths, grace * 2, grace));
    drop(lock);
    assert!(wait.extends(paths, grace * 2 + Duration::from_secs(1), grace));
    assert!(!wait.extends(paths, grace * 3, grace));
}
