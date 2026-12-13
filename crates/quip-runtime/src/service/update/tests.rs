use super::*;
use crate::binding::InstallationName;
use std::{fs, os::unix::fs::PermissionsExt, sync::Mutex};

const BEFORE: &[u8] = b"fixture executable one";
const CANDIDATE: &[u8] = b"fixture executable two";

pub(in crate::service) struct Fixture {
    _root: tempfile::TempDir,
    pub(in crate::service) manager: ServiceManager,
    pub(in crate::service) daemon: Arc<FakeDaemon>,
}

impl Fixture {
    pub(in crate::service) async fn new(running: bool) -> Self {
        Self::with_name(running, InstallationName::Quip).await
    }

    async fn with_name(running: bool, name: InstallationName) -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let executable = home.join("executable");
        fs::write(&executable, BEFORE).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let spec = ServiceSpec {
            platform: ServicePlatform::Launchd,
            executable,
            home: home.to_owned(),
            paths: RuntimePaths::new(home.join("state"), home.join("config")).unwrap(),
            uid: rustix::process::geteuid().as_raw(),
        };
        if name == InstallationName::Strapon {
            drop(crate::StateGuard::acquire(&spec.paths).unwrap());
            let path = spec.paths.state.join("binding.json");
            let binding = fs::read_to_string(&path).unwrap();
            fs::write(
                path,
                binding.replace(r#""application":"quip""#, r#""application":"strapon""#),
            )
            .unwrap();
        }
        let daemon = Arc::new(FakeDaemon {
            layout: ownership::paths(&spec, true).unwrap(),
            state: Mutex::new(FakeState::default()),
        });
        let manager = ServiceManager::new(spec, daemon.clone())
            .unwrap()
            .with_lifecycle(daemon.clone());
        manager.install().await.unwrap();
        if running {
            manager.start().await.unwrap();
        }
        daemon.state.lock().unwrap().actions.clear();
        Self {
            _root: root,
            manager,
            daemon,
        }
    }

    pub(in crate::service) fn manifest(&self) -> Manifest {
        ownership::read(&self.daemon.layout).unwrap().unwrap()
    }

    pub(in crate::service) fn add_candidate(&self) {
        fs::write(&self.manager.spec.executable, CANDIDATE).unwrap();
    }

    fn pending_update(&self) -> PendingUpdate {
        self.add_candidate();
        let layout = &self.daemon.layout;
        let executable = self
            .manager
            .stage_update(&ownership::hash(CANDIDATE))
            .unwrap();
        let contents = self.manager.render(layout, &executable).unwrap();
        PendingUpdate {
            version: 1,
            before: self.manifest(),
            candidate: Registration {
                executable,
                digest: ownership::hash(contents.as_bytes()),
                contents,
                installed: true,
                enabled: false,
                inhibited: true,
            },
            restart: true,
            phase: Phase::Applying,
        }
    }
}

pub(in crate::service) struct FakeDaemon {
    pub(in crate::service) layout: Layout,
    pub(in crate::service) state: Mutex<FakeState>,
}

#[derive(Default)]
pub(in crate::service) struct FakeState {
    enabled: bool,
    loaded: Option<PathBuf>,
    daemon: Option<LifecycleStatus>,
    receipt: Option<ShutdownOperation>,
    actions: Vec<Action>,
    pub(in crate::service) busy: bool,
    pub(in crate::service) fail_candidate: bool,
    failed_process_polls: usize,
    pid_counter: u32,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Enabled(bool),
    Start(Vec<u8>),
    Unload,
    Prepare(ShutdownTicket),
    Abort(ShutdownTicket),
    Commit(ShutdownTicket),
}

impl CommandRunner for FakeDaemon {
    fn run(&self, command: ManagerCommand) -> CommandFuture<'_> {
        Box::pin(async move {
            assert_eq!(command.program, Path::new("/bin/launchctl"));
            let mut output = CommandOutput {
                code: Some(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            };
            let mut state = self.state.lock().unwrap();
            let identity = &self.layout.identity;
            let name = command.arguments[0].to_str().unwrap();
            match name {
                "print-disabled" => {
                    let enabled = if state.enabled { "enabled" } else { "disabled" };
                    output.stdout = format!(
                        "disabled services = {{\n\t\"{}\" => {enabled}\n}}\n",
                        identity.service_id
                    )
                    .into_bytes();
                }
                "print" => match state.loaded.clone() {
                    Some(program) => {
                        let process = if state.failed_process_polls > 0 {
                            state.failed_process_polls -= 1;
                            "\tstate = running\n\tpid = 9001\n".into()
                        } else if let Some(daemon) = &state.daemon {
                            format!("\tstate = running\n\tpid = {}\n", daemon.identity.pid)
                        } else {
                            "\tstate = not running\n".into()
                        };
                        output.stdout = format!(
                            "\tpath = {}\n\tprogram = {}\n{process}",
                            identity.registration.display(),
                            program.display(),
                        )
                        .into_bytes();
                    }
                    None => {
                        output.code = Some(113);
                        output.stderr =
                            format!("Could not find service \"{}\"\n", identity.service_id)
                                .into_bytes();
                    }
                },
                "enable" | "disable" => {
                    let enabled = name == "enable";
                    if enabled != state.enabled {
                        state.enabled = enabled;
                        state.actions.push(Action::Enabled(enabled));
                    }
                }
                "bootstrap" | "kickstart" => {
                    assert!(state.enabled);
                    assert!(state.daemon.is_none());
                    assert_eq!(state.loaded.is_none(), name == "bootstrap");
                    let manifest = ownership::read(&self.layout)?.unwrap();
                    ownership::check_registration(&self.layout, &manifest)?;
                    let executable = manifest.current.executable;
                    let bytes = fs::read(&executable)?;
                    let fail = state.fail_candidate && bytes == CANDIDATE;
                    state.actions.push(Action::Start(bytes));
                    if fail {
                        state.loaded = Some(executable);
                        state.failed_process_polls = 3;
                        output.code = Some(1);
                    } else {
                        state.pid_counter += 1;
                        state.loaded = Some(executable.clone());
                        state.daemon = Some(LifecycleStatus {
                            identity: DaemonIdentity {
                                instance_id: CommandId::new(),
                                pid: 1000 + state.pid_counter,
                                state_dir: identity.state.clone(),
                                config_dir: identity.config.clone(),
                                executable,
                                service_id: Some(identity.service_id.clone()),
                            },
                            generation: 0,
                            admission_open: true,
                            operation: None,
                            settings: None,
                            goals_paused_at_startup: 0,
                        });
                    }
                }
                "bootout" => {
                    assert_eq!(state.failed_process_polls, 0);
                    assert!(state.daemon.is_none());
                    assert!(state.loaded.take().is_some());
                    state.actions.push(Action::Unload);
                }
                _ => panic!("unexpected launchd command: {name}"),
            }
            Ok(output)
        })
    }
}

impl LifecycleControl for FakeDaemon {
    fn inspect(&self) -> LifecycleFuture<'_, Option<LifecycleStatus>> {
        Box::pin(async { Ok(self.state.lock().unwrap().daemon.clone()) })
    }

    fn prepare<'a>(&'a self, ticket: &'a ShutdownTicket) -> LifecycleFuture<'a, LifecycleStatus> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let busy = state.busy;
            state.actions.push(Action::Prepare(ticket.clone()));
            let daemon = state.daemon.as_mut().unwrap();
            assert_eq!(ticket.instance_id, daemon.identity.instance_id);
            assert_eq!(ticket.generation, daemon.generation);
            assert!(daemon.admission_open);
            assert!(!ticket.force);
            daemon.generation += 1;
            daemon.admission_open = busy;
            daemon.operation = Some(ShutdownOperation {
                ticket: ticket.clone(),
                phase: if busy {
                    ShutdownPhase::Refused
                } else {
                    ShutdownPhase::Prepared
                },
                reason: None,
            });
            Ok(daemon.clone())
        })
    }

    fn abort<'a>(&'a self, ticket: &'a ShutdownTicket) -> LifecycleFuture<'a, LifecycleStatus> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.actions.push(Action::Abort(ticket.clone()));
            let daemon = state.daemon.as_mut().unwrap();
            let operation = daemon.operation.as_mut().unwrap();
            assert_eq!(&operation.ticket, ticket);
            operation.phase = ShutdownPhase::Aborted;
            daemon.admission_open = true;
            Ok(daemon.clone())
        })
    }

    fn commit<'a>(&'a self, ticket: &'a ShutdownTicket) -> LifecycleFuture<'a, LifecycleStatus> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            assert!(!state.enabled);
            assert!(!state.busy);
            state.actions.push(Action::Commit(ticket.clone()));
            let mut daemon = state.daemon.take().unwrap();
            let operation = daemon.operation.as_mut().unwrap();
            assert_eq!(&operation.ticket, ticket);
            assert_eq!(operation.phase, ShutdownPhase::Prepared);
            operation.phase = ShutdownPhase::Stopped;
            state.receipt = Some(operation.clone());
            Ok(daemon)
        })
    }

    fn receipt<'a>(
        &'a self,
        ticket: &'a ShutdownTicket,
    ) -> LifecycleFuture<'a, Option<ShutdownOperation>> {
        Box::pin(async move {
            Ok(self
                .state
                .lock()
                .unwrap()
                .receipt
                .clone()
                .filter(|operation| operation.ticket == *ticket))
        })
    }
}

#[tokio::test]
async fn update_replaces_running_daemon_after_exact_nonforced_shutdown() {
    let fixture = Fixture::new(true).await;
    let before = fixture.manifest();
    assert_eq!(before.application, "quip");
    assert!(before.identity.service_id.starts_with("io.quip.daemon."));
    assert_eq!(before.current.executable.file_name().unwrap(), "quip",);
    let previous_daemon = fixture.manager.status().await.unwrap().daemon.unwrap();
    fixture.add_candidate();

    let status = fixture.manager.update().await.unwrap();

    assert_eq!(status.manager_state, ManagerState::Running);
    assert_eq!(status.generation, before.generation + 1);
    assert!(status.enabled);
    assert!(!status.inhibited);
    assert!(status.pending.is_none());
    let daemon = status.daemon.unwrap();
    assert_ne!(daemon.instance_id, previous_daemon.instance_id);
    assert_eq!(status.executable.as_ref(), Some(&daemon.executable));
    assert_eq!(fs::read(&daemon.executable).unwrap(), CANDIDATE);
    assert_eq!(daemon.executable.file_name().unwrap(), "quip");
    let updated = fixture.manifest();
    assert_eq!(updated.current.executable, daemon.executable);
    assert_eq!(
        updated.previous.unwrap().executable,
        previous_daemon.executable
    );
    let state = fixture.daemon.state.lock().unwrap();
    let receipt = state.receipt.as_ref().unwrap();
    assert_eq!(receipt.ticket.instance_id, previous_daemon.instance_id);
    assert!(!receipt.ticket.force);
    assert!(
        state
            .actions
            .contains(&Action::Commit(receipt.ticket.clone()))
    );
}

#[tokio::test]
async fn update_preserves_legacy_binding_registration_name_and_executable_layout() {
    let fixture = Fixture::with_name(true, InstallationName::Strapon).await;
    let before = fixture.manifest();
    let binding_path = before.identity.state.join("binding.json");
    let binding = fs::read(&binding_path).unwrap();
    assert_eq!(before.application, "strapon");
    let mut identity_bytes = before.identity.uid.to_be_bytes().to_vec();
    identity_bytes.extend(before.identity.state.as_os_str().as_encoded_bytes());
    let service_id = format!(
        "io.strapon.daemon.{}",
        &ownership::hash(&identity_bytes)[..32]
    );
    assert_eq!(before.identity.service_id, service_id);
    assert!(
        before
            .identity
            .registration
            .ends_with(format!("{service_id}.plist"))
    );
    let bin = before.identity.config.join("service/bin");
    assert_eq!(
        before.current.executable,
        bin.join(ownership::hash(BEFORE)).join("strapon")
    );
    fixture.add_candidate();
    let digest = ownership::hash(CANDIDATE);
    let staged = fixture.manager.stage_update(&digest).unwrap();
    assert_eq!(staged, bin.join(&digest).join("strapon"));
    assert_eq!(fixture.manager.staged_update(&digest).unwrap(), staged);
    let mut spec = fixture.manager.spec.clone();
    spec.executable = staged.clone();
    let updater = ServiceManager::new(spec, fixture.daemon.clone())
        .unwrap()
        .with_lifecycle(fixture.daemon.clone());

    let status = updater.update().await.unwrap();

    assert_eq!(status.manager_state, ManagerState::Running);
    assert_eq!(status.executable, Some(staged));
    let updated = fixture.manifest();
    assert_eq!(updated.application, "strapon");
    assert_eq!(updated.identity, before.identity);
    assert_eq!(updated.previous.as_ref(), Some(&before.current));
    assert_eq!(fs::read(binding_path).unwrap(), binding);
    assert_eq!(fs::read(before.current.executable).unwrap(), BEFORE);
}

#[tokio::test]
async fn busy_update_preserves_active_daemon_and_enablement() {
    let fixture = Fixture::new(true).await;
    let before = fixture.manifest();
    let previous_daemon = fixture.manager.status().await.unwrap().daemon.unwrap();
    fixture.daemon.state.lock().unwrap().busy = true;
    fixture.add_candidate();

    assert!(matches!(
        fixture.manager.update().await,
        Err(ServiceError::Busy(_))
    ));

    assert_eq!(fixture.manifest(), before);
    let status = fixture.manager.status().await.unwrap();
    assert!(status.enabled);
    assert!(!status.inhibited);
    assert!(status.pending.is_none());
    assert_eq!(status.daemon, Some(previous_daemon));
    let state = fixture.daemon.state.lock().unwrap();
    assert!(state.daemon.as_ref().unwrap().admission_open);
    assert!(state.receipt.is_none());
    let [Action::Prepare(prepared), Action::Abort(aborted)] = state.actions.as_slice() else {
        panic!(
            "busy update mutated the running service: {:?}",
            state.actions
        );
    };
    assert_eq!(prepared, aborted);
}

#[tokio::test]
async fn failed_candidate_activation_restores_and_restarts_previous_daemon() {
    let fixture = Fixture::new(true).await;
    let before = fixture.manifest();
    let previous_daemon = fixture.manager.status().await.unwrap().daemon.unwrap();
    fixture.add_candidate();
    fixture.daemon.state.lock().unwrap().fail_candidate = true;

    assert!(fixture.manager.update().await.is_err());

    let status = fixture.manager.status().await.unwrap();
    assert!(status.enabled);
    assert!(!status.inhibited);
    assert!(status.pending.is_none());
    assert_eq!(status.manager_state, ManagerState::Running);
    let daemon = status.daemon.unwrap();
    assert_ne!(daemon.instance_id, previous_daemon.instance_id);
    assert_eq!(daemon.executable, previous_daemon.executable);
    assert_eq!(fixture.manifest().current, before.current);
    let state = fixture.daemon.state.lock().unwrap();
    let starts: Vec<_> = state
        .actions
        .iter()
        .filter_map(|action| match action {
            Action::Start(bytes) => Some(bytes.as_slice()),
            _ => None,
        })
        .collect();
    assert_eq!(starts, [CANDIDATE, BEFORE]);
}

#[tokio::test]
async fn unchanged_update_leaves_running_instance_alone() {
    let fixture = Fixture::new(true).await;
    let before = fixture.manifest();
    let previous_daemon = fixture.manager.status().await.unwrap().daemon.unwrap();

    let status = fixture.manager.update().await.unwrap();

    assert_eq!(status.daemon, Some(previous_daemon));
    assert_eq!(fixture.manifest(), before);
    assert!(fixture.daemon.state.lock().unwrap().actions.is_empty());
}

#[tokio::test]
async fn update_preserves_intentionally_disabled_service() {
    let fixture = Fixture::new(false).await;
    let before = fixture.manifest();
    fixture.add_candidate();

    let status = fixture.manager.update().await.unwrap();

    assert_eq!(status.manager_state, ManagerState::Unloaded);
    assert_eq!(status.generation, before.generation + 1);
    assert!(!status.enabled);
    assert!(status.inhibited);
    assert!(status.daemon.is_none());
    let updated = fixture.manifest();
    assert_eq!(
        status.executable.as_ref(),
        Some(&updated.current.executable)
    );
    assert_eq!(fs::read(&updated.current.executable).unwrap(), CANDIDATE);
    assert_eq!(
        updated.previous.unwrap().executable,
        before.current.executable
    );
    assert!(fixture.daemon.state.lock().unwrap().actions.is_empty());
}

#[tokio::test]
async fn staging_checks_approved_bytes_without_touching_the_running_daemon() {
    let fixture = Fixture::new(true).await;
    let before = fixture.manifest();
    let previous_daemon = fixture.manager.status().await.unwrap().daemon.unwrap();
    fixture.add_candidate();
    let approved = ownership::hash(CANDIDATE);

    assert!(
        fixture
            .manager
            .stage_update(&ownership::hash(b"different candidate"))
            .is_err()
    );
    let executable = fixture.manager.stage_update(&approved).unwrap();
    assert_eq!(
        fixture.manager.staged_update(&approved).unwrap(),
        executable
    );
    assert_eq!(fs::read(&executable).unwrap(), CANDIDATE);
    fs::write(&executable, b"unexpected bytes").unwrap();
    assert!(fixture.manager.staged_update(&approved).is_err());

    assert_eq!(fixture.manifest(), before);
    assert_eq!(
        fixture.manager.status().await.unwrap().daemon,
        Some(previous_daemon)
    );
    assert!(fixture.daemon.state.lock().unwrap().actions.is_empty());
}

#[tokio::test]
async fn recovering_a_published_update_rejects_changed_candidate_bytes() {
    let fixture = Fixture::new(true).await;
    let layout = &fixture.daemon.layout;
    let update = fixture.pending_update();
    let before = &update.before;
    let candidate = &update.candidate;
    fixture.manager.stop(false).await.unwrap();
    ownership::save_update(layout, &update).unwrap();
    ownership::activate_file(layout, candidate, false).unwrap();
    ownership::save(
        layout,
        &Manifest {
            current: candidate.clone(),
            previous: Some(before.current.clone()),
            generation: before.generation + 1,
            ..fixture.manifest()
        },
    )
    .unwrap();
    fixture.daemon.state.lock().unwrap().actions.clear();
    fs::write(&candidate.executable, b"unexpected bytes").unwrap();

    assert!(fixture.manager.update().await.is_err());

    assert_eq!(&fixture.manifest(), before);
    assert_eq!(
        fixture
            .manager
            .status()
            .await
            .unwrap()
            .daemon
            .unwrap()
            .executable,
        before.current.executable,
    );
    let state = fixture.daemon.state.lock().unwrap();
    let starts: Vec<_> = state
        .actions
        .iter()
        .filter_map(|action| match action {
            Action::Start(bytes) => Some(bytes.as_slice()),
            _ => None,
        })
        .collect();
    assert_eq!(starts, [BEFORE]);
}

#[tokio::test]
async fn recovering_before_drain_discards_a_changed_candidate_without_stopping_the_daemon() {
    let fixture = Fixture::new(true).await;
    let layout = &fixture.daemon.layout;
    let previous_daemon = fixture.manager.status().await.unwrap().daemon.unwrap();
    let update = fixture.pending_update();
    ownership::save_update(layout, &update).unwrap();
    fs::write(&update.candidate.executable, b"unexpected bytes").unwrap();

    assert!(fixture.manager.update().await.is_err());

    assert_eq!(fixture.manifest(), update.before);
    assert_eq!(
        fixture.manager.status().await.unwrap().daemon,
        Some(previous_daemon)
    );
    assert!(ownership::read_update(layout).unwrap().is_none());
    assert!(fixture.daemon.state.lock().unwrap().actions.is_empty());
}

/// Clients read the service's records while no daemon answers
/// (`crate::daemon_state`), as JSON values: these are the records the
/// service writes at each step of an update.
#[tokio::test]
async fn clients_read_each_step_of_an_update_from_the_service_records() {
    use crate::daemon_state::{DaemonTransition, daemon_transition};
    let fixture = Fixture::new(true).await;
    let paths = &fixture.manager.spec.paths;
    let layout = &fixture.daemon.layout;
    assert_eq!(daemon_transition(paths), DaemonTransition::Starting);

    let update = fixture.pending_update();
    ownership::save_update(layout, &update).unwrap();
    assert_eq!(
        daemon_transition(paths),
        DaemonTransition::Updating { revision: None }
    );
    let digest = ownership::hash(CANDIDATE);
    fs::write(
        paths.config.join(format!("source-update-{digest}.rev")),
        "1e0240e8bf3d5156d7f26d8d4d7cbfc599012a06\n",
    )
    .unwrap();
    assert_eq!(
        daemon_transition(paths),
        DaemonTransition::Updating {
            revision: Some("1e0240e8".into())
        }
    );
    ownership::remove_update(layout).unwrap();

    let mut manifest = fixture.manifest();
    for pending in ["stopping", "committing_stop", "starting"] {
        manifest.pending = Some(pending.into());
        ownership::save(layout, &manifest).unwrap();
        assert_eq!(
            daemon_transition(paths),
            DaemonTransition::Restarting,
            "{pending}"
        );
    }
    manifest.pending = None;
    ownership::save(layout, &manifest).unwrap();
    fixture.manager.stop(false).await.unwrap();
    assert_eq!(daemon_transition(paths), DaemonTransition::Stopped);
}
