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
        Self::with_platform(running, name, ServicePlatform::Launchd).await
    }

    async fn with_platform(
        running: bool,
        name: InstallationName,
        platform: ServicePlatform,
    ) -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let executable = home.join("executable");
        fs::write(&executable, BEFORE).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let spec = ServiceSpec {
            platform,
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
        if platform == ServicePlatform::Systemd {
            let paths = &manager.spec.paths;
            for (path, data) in [
                (
                    paths.config.join("settings.toml"),
                    "schema_version = 1\nrevision = 1\nauto_update = false\n[execution]\nmode = \"journal_only\"\n",
                ),
                (paths.state.join("inference-engine"), "inhibited-v1\n"),
            ] {
                fs::write(&path, data).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            }
            drop(quip_store::Store::open(paths.database()).unwrap());
        }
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
    fail_reload: bool,
    retry_delay: bool,
    loaded_unit: Option<String>,
    poll_fault: Option<(usize, PollFault)>,
    reload_fault: Option<(bool, PollFault)>,
    fail_before_reload: Option<bool>,
    retry_polls: usize,
    drop_in: bool,
    loaded_pause: bool,
    interrupt_reload: Option<bool>,
    pause_changes: Vec<bool>,
    fail_unpinned_preflight: bool,
    failed_process_polls: usize,
    pid_counter: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PollFault {
    Pid,
    Job,
    Stale,
    Policy,
    Edit,
}

impl FakeState {
    // Use what the manager actually loaded. Its executable can differ
    // from the current owner across the installation boundary.
    fn load_unit(&mut self, contents: Option<String>) {
        self.loaded = contents.as_deref().map(|text| {
            let line = text
                .lines()
                .find_map(|l| l.strip_prefix("ExecStart=:\""))
                .unwrap();
            PathBuf::from(line.split_once('"').unwrap().0.replace("%%", "%"))
        });
        self.loaded_pause = contents.as_deref().is_some_and(|text| {
            text.ends_with("[Unit]\nConditionPathExists=!/\n\n[Service]\nRestart=no\n")
        });
        self.loaded_unit = contents;
    }

    fn next_poll(&mut self) -> Option<PollFault> {
        match self.poll_fault.take()? {
            (0, fault) => Some(fault),
            (remaining, fault) => {
                self.poll_fault = Some((remaining - 1, fault));
                None
            }
        }
    }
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

impl FakeDaemon {
    fn reboot_into_retry(&self) {
        let mut state = self.state.lock().unwrap();
        assert!(state.enabled && state.daemon.is_none());
        state.load_unit(Some(
            fs::read_to_string(&self.layout.identity.registration).unwrap(),
        ));
        assert!(!state.loaded_pause);
        state.retry_delay = true;
    }
}

impl CommandRunner for FakeDaemon {
    fn run(&self, command: ManagerCommand) -> CommandFuture<'_> {
        Box::pin(async move {
            let systemd = self.layout.identity.platform == ServicePlatform::Systemd;
            assert_eq!(
                command.program,
                Path::new(if systemd {
                    "/usr/bin/systemctl"
                } else {
                    "/bin/launchctl"
                })
            );
            let mut output = CommandOutput {
                code: Some(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            };
            let mut state = self.state.lock().unwrap();
            let identity = &self.layout.identity;
            let name = command.arguments[usize::from(systemd)].to_str().unwrap();
            match name {
                "show" => {
                    let loaded = state.loaded.is_some();
                    let recovery = command
                        .arguments
                        .last()
                        .is_some_and(|v| v.to_string_lossy().ends_with(",SubState,Job,Restart"));
                    let fault = if recovery {
                        assert!(command.arguments.iter().any(|v| v == "--all"));
                        if state.loaded_pause && state.retry_delay {
                            if state.retry_polls == 0 {
                                state.retry_delay = false;
                            } else {
                                state.retry_polls -= 1;
                            }
                        }
                        state.next_poll()
                    } else {
                        None
                    };
                    let pid = if fault == Some(PollFault::Pid) {
                        9002
                    } else {
                        state.daemon.as_ref().map_or(0, |d| d.identity.pid)
                    };
                    let file = if loaded {
                        identity.registration.to_string_lossy().into_owned()
                    } else {
                        String::new()
                    };
                    let load = if loaded { "loaded" } else { "not-found" };
                    let (active, sub) = if state.retry_delay {
                        ("activating", "auto-restart")
                    } else if pid > 0 {
                        ("active", "running")
                    } else {
                        ("inactive", "dead")
                    };
                    let extra = if recovery {
                        let job = if fault == Some(PollFault::Job) {
                            "42"
                        } else {
                            ""
                        };
                        let restart = if state.loaded_pause != (fault == Some(PollFault::Policy)) {
                            "no"
                        } else {
                            "on-failure"
                        };
                        format!("SubState={sub}\nJob={job}\nRestart={restart}\n")
                    } else {
                        String::new()
                    };
                    let drop_in = if state.drop_in { "/external.conf" } else { "" };
                    let enabled = if state.enabled { "enabled" } else { "disabled" };
                    let stale = if fault == Some(PollFault::Stale)
                        || state.loaded_unit != fs::read_to_string(&identity.registration).ok()
                    {
                        "yes"
                    } else {
                        "no"
                    };
                    output.stdout=format!("LoadState={load}\nActiveState={active}\nUnitFileState={enabled}\nMainPID={pid}\nControlPID=0\nFragmentPath={file}\nDropInPaths={drop_in}\nNeedDaemonReload={stale}\n{extra}").into_bytes();
                    if fault == Some(PollFault::Edit) {
                        fs::write(&identity.registration, b"another writer")?;
                    }
                }
                "daemon-reload" => {
                    let contents = fs::read_to_string(&identity.registration).ok();
                    let paused = contents.as_deref().is_some_and(|s| {
                        s.ends_with("[Unit]\nConditionPathExists=!/\n\n[Service]\nRestart=no\n")
                    });
                    if state.fail_before_reload == Some(paused) {
                        state.fail_before_reload = None;
                        output.code = Some(1);
                        return Ok(output);
                    }
                    if paused || state.loaded_pause {
                        assert!(state.enabled && state.daemon.is_none());
                        assert!(
                            crate::StateGuard::acquire(
                                &RuntimePaths::new(&identity.state, &identity.config).unwrap()
                            )
                            .is_err()
                        );
                        state.pause_changes.push(paused);
                        if state.interrupt_reload == Some(paused) {
                            state.interrupt_reload = None;
                            output.code = Some(1);
                        }
                    }
                    state.load_unit(contents);
                    if let Some((when, fault)) = state.reload_fault
                        && when == paused
                    {
                        state.reload_fault = None;
                        state.poll_fault = Some((0, fault));
                    }
                    if std::mem::take(&mut state.fail_reload) {
                        output.code = Some(1);
                    }
                }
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
                "bootstrap" | "kickstart" | "start" => {
                    assert!(state.enabled);
                    assert!(state.daemon.is_none());
                    assert_eq!(state.loaded.is_none(), name == "bootstrap");
                    let manifest = ownership::read(&self.layout)?.unwrap();
                    ownership::check_registration(&self.layout, &manifest)?;
                    let executable = manifest.current.executable;
                    if systemd {
                        assert_eq!(state.loaded.as_ref(), Some(&executable));
                    }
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
                        if systemd {
                            let store =
                                crate::settings::SettingsStore::open(&identity.config).unwrap();
                            let snapshot = store.load().unwrap();
                            let daemon = state.daemon.as_ref().unwrap();
                            store
                                .record_applied(
                                    &identity.state,
                                    Some(&snapshot),
                                    &snapshot.settings,
                                    &daemon.identity,
                                    crate::now_ms(),
                                )
                                .unwrap();
                        }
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
            assert_eq!(
                state.enabled,
                self.layout.identity.platform == ServicePlatform::Systemd
            );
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

async fn drain_fixture() -> (Fixture, CommandId, PathBuf, String) {
    let fixture =
        Fixture::with_platform(true, InstallationName::Quip, ServicePlatform::Systemd).await;
    let path = fixture.daemon.layout.identity.home.join("launcher");
    fs::write(&path, BEFORE).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    fixture.add_candidate();
    let id = CommandId::new();
    let proof = drain_call(&fixture, id, &path, DrainAction::Review, None)
        .await
        .unwrap()
        .drain_proof;
    (fixture, id, path, proof)
}

async fn drain_call(
    fixture: &Fixture,
    id: CommandId,
    path: &Path,
    action: DrainAction,
    expected: Option<&str>,
) -> ServiceResult<DrainResponse> {
    request_drain(fixture, id, path, action, expected, None).await
}

async fn request_drain(
    fixture: &Fixture,
    id: CommandId,
    path: &Path,
    action: DrainAction,
    expected: Option<&str>,
    unpin: Option<DrainUnpin<'_>>,
) -> ServiceResult<DrainResponse> {
    let manager = &fixture.manager;
    let digest = ownership::hash(&fs::read(&manager.spec.executable)?);
    manager
        .update_drained_from(
            DrainRequest {
                approval: id,
                digest: &digest,
                launcher: path,
                action,
                expected,
                unpin,
                recovery: None,
            },
            &manager.spec.executable,
            |settings| {
                assert!(unpin.is_some() && action != DrainAction::Cancel);
                assert!(matches!(&settings.execution,
                    crate::settings::ExecutionSettings::ManagedLlamaCpp(m) if m.context_tokens.is_none()));
                let store = crate::settings::SettingsStore::open(&manager.spec.paths.config).unwrap();
                assert!(store.lock_activation().is_err());
                if fixture.daemon.state.lock().unwrap().fail_unpinned_preflight {
                    return Err(ServiceError::Invalid("unavailable unpinned profile".into()));
                }
                Ok(())
            },
            |candidate, _| {
                assert!(action == DrainAction::Install);
                let temp = path.with_extension("link");
                std::os::unix::fs::symlink(candidate, &temp)?;
                fs::rename(temp, path)
            },
        )
        .await
}

async fn migrate(
    fixture: &Fixture,
    id: CommandId,
    path: &Path,
    proof: &str,
    activate: bool,
) -> ServiceResult<ServiceStatus> {
    let action = if activate {
        DrainAction::Activate
    } else {
        DrainAction::Install
    };
    drain_call(fixture, id, path, action, Some(proof))
        .await
        .map(|response| response.status)
}

#[tokio::test]
async fn drain_preserves_enablement_and_requires_explicit_activation_on_retry() {
    let (fixture, id, path, proof) = drain_fixture().await;
    let manager = &fixture.manager;
    let layout = &fixture.daemon.layout;
    let queue = crate::update_queue::UpdateQueue::open(&manager.spec.paths)
        .unwrap()
        .unwrap();
    let original = manager.status().await.unwrap().daemon.unwrap();
    assert!(migrate(&fixture, id, &path, &proof, true).await.is_err());
    fixture.daemon.state.lock().unwrap().busy = true;
    assert!(matches!(
        migrate(&fixture, id, &path, &proof, false).await,
        Err(ServiceError::Busy(_))
    ));
    assert_eq!(
        manager.status().await.unwrap().daemon,
        Some(original.clone())
    );
    assert!(queue.claim(|_| panic!()).is_err());
    assert!(manager.update().await.is_err());
    assert!(
        migrate(&fixture, CommandId::new(), &path, &proof, false)
            .await
            .is_err()
    );
    assert!(
        migrate(&fixture, id, &path.with_extension("wrong"), &proof, false)
            .await
            .is_err()
    );
    {
        let mut state = fixture.daemon.state.lock().unwrap();
        state.busy = false;
        state.fail_reload = true;
    }
    assert!(migrate(&fixture, id, &path, &proof, false).await.is_err());
    assert_eq!(fixture.manifest().pending.as_deref(), Some("installing"));
    let state = manager.status().await.unwrap();
    assert!(state.enabled && state.inhibited && state.daemon.is_none());
    assert_eq!(fs::read(&path).unwrap(), BEFORE);
    assert!(migrate(&fixture, id, &path, &proof, true).await.is_err());
    // The rename already happened. A second sync failure still blocks
    // reload, publication and clearing the installing flag.
    for _ in 0..2 {
        ownership::FAIL_SYNC.set(true);
        assert!(migrate(&fixture, id, &path, &proof, false).await.is_err());
        assert!(!ownership::FAIL_SYNC.get());
        assert_eq!(fixture.manifest().pending.as_deref(), Some("installing"));
        assert_eq!(fs::read(&path).unwrap(), BEFORE);
    }
    let status = migrate(&fixture, id, &path, &proof, false).await.unwrap();
    assert!(status.enabled && status.inhibited && status.daemon.is_none());
    assert_eq!(status.pending.as_deref(), Some("awaiting_activation"));
    assert_eq!(
        fs::read_link(&path).unwrap(),
        fixture.manifest().current.executable
    );
    assert!(manager.start().await.is_err());
    assert!(manager.stop(false).await.is_err());
    assert!(manager.update().await.is_err());
    {
        let mut state = fixture.daemon.state.lock().unwrap();
        state.enabled = false;
    }
    assert!(migrate(&fixture, id, &path, &proof, true).await.is_err());
    {
        let mut state = fixture.daemon.state.lock().unwrap();
        assert!(!state.enabled);
        state.enabled = true;
        state.fail_candidate = true;
    }
    assert!(migrate(&fixture, id, &path, &proof, true).await.is_err());
    assert_eq!(fixture.manifest().pending.as_deref(), Some("starting"));
    assert!(migrate(&fixture, id, &path, &proof, false).await.is_err());
    assert!(manager.update().await.is_err());
    let transaction = ownership::read_update(layout).unwrap().unwrap();
    fixture.daemon.state.lock().unwrap().fail_candidate = false;
    let status = migrate(&fixture, id, &path, &proof, true).await.unwrap();
    assert!(status.enabled && !status.inhibited && status.pending.is_none());
    assert_ne!(original, status.daemon.clone().unwrap());
    assert_eq!(queue.stamp().unwrap(), Some(id));
    assert!(!queue.has_pending().unwrap());
    assert!(migrate(&fixture, id, &path, &proof, true).await.is_err());
    // Crash after completing the queue and before removing the transaction.
    ownership::save_update(layout, &transaction).unwrap();
    assert!(manager.stage_update(&ownership::hash(CANDIDATE)).is_err());
    assert_eq!(
        migrate(&fixture, id, &path, &proof, true)
            .await
            .unwrap()
            .daemon,
        status.daemon
    );
    assert!(ownership::read_update(layout).unwrap().is_none());
    // Lose the daemon in the same completion interval. The failed retry
    // starts from the active candidate flags and must itself remain retryable.
    ownership::save_update(layout, &transaction).unwrap();
    {
        let mut state = fixture.daemon.state.lock().unwrap();
        state.daemon = None;
        state.fail_candidate = true;
    }
    assert!(migrate(&fixture, id, &path, &proof, true).await.is_err());
    assert_eq!(fixture.manifest().pending.as_deref(), Some("starting"));
    fixture.daemon.state.lock().unwrap().fail_candidate = false;
    let retry = migrate(&fixture, id, &path, &proof, true).await.unwrap();
    assert!(retry.enabled && !retry.inhibited && retry.daemon != status.daemon);
    assert!(ownership::read_update(layout).unwrap().is_none());
    let state = fixture.daemon.state.lock().unwrap();
    assert!(state.enabled);
    assert!(state.actions.iter().all(|a| match a {
        Action::Enabled(_) | Action::Unload => false,
        Action::Start(bytes) => bytes == CANDIDATE,
        Action::Commit(t) | Action::Prepare(t) | Action::Abort(t) =>
            !t.force && t.instance_id == original.instance_id,
    }));
}

#[tokio::test]
async fn publication_failure_cannot_start_the_new_daemon() {
    let (fixture, id, path, proof) = drain_fixture().await;
    let manager = &fixture.manager;
    let layout = &fixture.daemon.layout;
    let digest = ownership::hash(CANDIDATE);
    let intent = layout.identity.state.join("inference-engine");
    fs::write(&intent, b"enabled-v1\n").unwrap();
    assert!(migrate(&fixture, id, &path, &proof, false).await.is_err());
    assert!(ownership::read_update(layout).unwrap().is_none());
    fs::write(&intent, b"inhibited-v1\n").unwrap();
    for renamed in [false, true] {
        assert!(
            manager
                .update_drained_from(
                    DrainRequest {
                        approval: id,
                        digest: &digest,
                        launcher: &path,
                        action: DrainAction::Install,
                        expected: Some(&proof),
                        unpin: None,
                        recovery: None,
                    },
                    &manager.spec.executable,
                    |_| panic!("unchanged settings need no unpin"),
                    |candidate, _| {
                        assert!(ownership::lock(layout).is_err());
                        assert!(
                            crate::update_queue::UpdateQueue::open(&manager.spec.paths)
                                .unwrap()
                                .unwrap()
                                .claim(|_| panic!())
                                .is_err()
                        );
                        if renamed {
                            fs::remove_file(&path)?;
                            std::os::unix::fs::symlink(candidate, &path)?;
                        }
                        Err(std::io::Error::other("interrupted publication"))
                    }
                )
                .await
                .is_err()
        );
        let status = manager.status().await.unwrap();
        assert!(status.inhibited && status.enabled && status.daemon.is_none());
        assert!(migrate(&fixture, id, &path, &proof, true).await.is_err());
    }
    migrate(&fixture, id, &path, &proof, false).await.unwrap();
    let target = fs::read_link(&path).unwrap();
    fs::write(&target, BEFORE).unwrap();
    assert!(migrate(&fixture, id, &path, &proof, true).await.is_err());
    fs::write(&target, CANDIDATE).unwrap();
    fs::write(&intent, b"enabled-v1\n").unwrap();
    assert!(migrate(&fixture, id, &path, &proof, true).await.is_err());
    fs::write(&intent, b"inhibited-v1\n").unwrap();
    let settings = layout.identity.config.join("settings.toml");
    let saved = fs::read(&settings).unwrap();
    fs::write(&settings, [saved.as_slice(), b"\n"].concat()).unwrap();
    assert!(migrate(&fixture, id, &path, &proof, true).await.is_err());
    fs::write(&settings, saved).unwrap();
    assert!(fixture.daemon.state.lock().unwrap().daemon.is_none());
    migrate(&fixture, id, &path, &proof, true).await.unwrap();
}

async fn replace_before(fixture: &Fixture) {
    let manager = &fixture.manager;
    let layout = &fixture.daemon.layout;
    fixture.daemon.state.lock().unwrap().daemon = None;
    manager
        .activate_manager(layout, &fixture.manifest())
        .await
        .unwrap();
}

#[tokio::test]
async fn drained_approval_is_bound_to_the_reviewed_instance_and_directories() {
    let (fixture, id, path, proof) = drain_fixture().await;
    let (other, _, other_launcher, _) = drain_fixture().await;
    assert!(
        migrate(&other, id, &other_launcher, &proof, false)
            .await
            .is_err()
    );
    replace_before(&fixture).await;
    assert!(migrate(&fixture, id, &path, &proof, false).await.is_err());
    for f in [&fixture, &other] {
        assert!(ownership::read_update(&f.daemon.layout).unwrap().is_none());
        assert!(
            !f.manager
                .spec
                .paths
                .config
                .join("pending-update.json")
                .exists()
        );
        assert_eq!(f.manifest().generation, 1);
    }
}

#[tokio::test]
async fn drained_install_replay_after_intervening_generation_is_rejected() {
    let (fixture, id, path, proof) = drain_fixture().await;
    let source = &fixture.manager.spec.executable;
    migrate(&fixture, id, &path, &proof, false).await.unwrap();
    migrate(&fixture, id, &path, &proof, true).await.unwrap();
    fs::write(source, BEFORE).unwrap();
    let next = CommandId::new();
    let second = drain_call(&fixture, next, &path, DrainAction::Review, None)
        .await
        .unwrap();
    assert_eq!(second.prior_stamp, Some(id));
    migrate(&fixture, next, &path, &second.drain_proof, false)
        .await
        .unwrap();
    migrate(&fixture, next, &path, &second.drain_proof, true)
        .await
        .unwrap();
    let before = fixture.manifest();
    let live = fixture.manager.status().await.unwrap().daemon;
    fs::write(source, CANDIDATE).unwrap();
    for activate in [false, true] {
        assert!(
            migrate(&fixture, id, &path, &proof, activate)
                .await
                .is_err()
        );
    }
    assert_eq!(fixture.manifest(), before);
    assert_eq!(fixture.manager.status().await.unwrap().daemon, live);
    assert!(
        ownership::read_update(&fixture.daemon.layout)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn untouched_drain_can_retire_after_restart_and_after_reservation_interruption() {
    for lost_marker in [false, true] {
        let (fixture, id, path, proof) = drain_fixture().await;
        let layout = &fixture.daemon.layout;
        let manager = &fixture.manager;
        let before = fixture.manifest();
        fixture.daemon.state.lock().unwrap().busy = true;
        assert!(matches!(
            migrate(&fixture, id, &path, &proof, false).await,
            Err(ServiceError::Busy(_))
        ));
        fixture.daemon.state.lock().unwrap().busy = false;
        assert_eq!(fixture.manifest(), before);
        if lost_marker {
            // Reconstruct the interval after reservation and before saving authority.
            ownership::remove_update(layout).unwrap();
        }
        let queue = crate::update_queue::UpdateQueue::open(&manager.spec.paths)
            .unwrap()
            .unwrap();
        assert!(
            queue
                .stage_for_install(None, &ownership::hash(CANDIDATE), Some(&path), |_| panic!())
                .is_err()
        );
        replace_before(&fixture).await;
        let replacement = manager.status().await.unwrap().daemon;
        if !lost_marker {
            assert!(migrate(&fixture, id, &path, &proof, false).await.is_err());
        }
        assert!(
            drain_call(&fixture, id, &path, DrainAction::Cancel, Some("wrong"))
                .await
                .is_err()
        );
        for boundary in [1, 2] {
            handover::CANCEL_AT.set(boundary);
            let result = drain_call(&fixture, id, &path, DrainAction::Cancel, Some(&proof)).await;
            handover::CANCEL_AT.set(0);
            assert!(matches!(result, Err(ServiceError::Degraded(_))));
            assert!(ownership::read_update(layout).unwrap().is_some());
            assert_eq!(fixture.manifest(), before);
            assert!(migrate(&fixture, id, &path, &proof, false).await.is_err());
        }
        let status = drain_call(&fixture, id, &path, DrainAction::Cancel, Some(&proof))
            .await
            .unwrap();
        assert_eq!(status.status.daemon, replacement);
        assert_eq!(queue.stamp().unwrap(), Some(id));
        assert!(!queue.has_pending().unwrap());
        assert!(ownership::read_update(layout).unwrap().is_none());
        assert_eq!(fixture.manifest(), before);
        assert!(migrate(&fixture, id, &path, &proof, false).await.is_err());
        let fresh = CommandId::new();
        let new = drain_call(&fixture, fresh, &path, DrainAction::Review, None)
            .await
            .unwrap();
        migrate(&fixture, fresh, &path, &new.drain_proof, false)
            .await
            .unwrap();
        assert!(
            drain_call(
                &fixture,
                fresh,
                &path,
                DrainAction::Cancel,
                Some(&new.drain_proof)
            )
            .await
            .is_err()
        );
        migrate(&fixture, fresh, &path, &new.drain_proof, true)
            .await
            .unwrap();
    }
}

const PINNED: &str = r#"schema_version = 1
revision = 7
auto_update = false
[execution]
mode = "managed_llama_cpp"
context_tokens = 184320
output_tokens = 8192
[capacity]
# Preserve this order.
gpus = ["GPU-12345678-0000-0000-0000-000000000002", "GPU-12345678-0000-0000-0000-000000000001"]
"#;

struct PinnedDrain {
    fixture: Fixture,
    path: PathBuf,
    store: crate::settings::SettingsStore,
    stamp: crate::settings::SettingsStamp,
    id: CommandId,
}

impl PinnedDrain {
    async fn new(original: &str) -> Self {
        let fixture =
            Fixture::with_platform(false, InstallationName::Quip, ServicePlatform::Systemd).await;
        let layout = &fixture.daemon.layout;
        let path = layout.identity.home.join("launcher");
        fs::write(&path, BEFORE).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        let store = crate::settings::SettingsStore::open(&layout.identity.config).unwrap();
        fs::write(layout.identity.config.join("settings.toml"), original).unwrap();
        let stamp = store.load().unwrap().stamp;
        fixture.manager.start().await.unwrap();
        fixture.daemon.state.lock().unwrap().actions.clear();
        fixture.add_candidate();
        Self {
            fixture,
            path,
            store,
            stamp,
            id: CommandId::new(),
        }
    }

    fn edit(&self) -> DrainUnpin<'_> {
        DrainUnpin {
            context_tokens: 184_320,
            expected: &self.stamp,
        }
    }

    async fn call(&self, action: DrainAction, proof: Option<&str>) -> ServiceResult<DrainResponse> {
        request_drain(
            &self.fixture,
            self.id,
            &self.path,
            action,
            proof,
            Some(self.edit()),
        )
        .await
    }

    async fn proof(&self) -> String {
        self.call(DrainAction::Review, None)
            .await
            .unwrap()
            .drain_proof
    }

    fn document(&self) -> PathBuf {
        self.fixture
            .daemon
            .layout
            .identity
            .config
            .join("settings.toml")
    }

    fn offline(&self, expected: &str) {
        let layout = &self.fixture.daemon.layout;
        let saved = ownership::read_update(layout).unwrap().unwrap();
        assert_eq!(saved.activity(), "unpinning");
        let manifest = self.fixture.manifest();
        assert!(manifest.current.enabled && manifest.current.inhibited);
        assert!(manifest.pending.is_none() && manifest.shutdown_ticket.is_none());
        assert_eq!(manifest.version, 2);
        assert_eq!(manifest.drained_generation, Some(2));
        assert_eq!(
            fs::read_link(&self.path).unwrap(),
            manifest.current.executable
        );
        let state = self.fixture.daemon.state.lock().unwrap();
        assert!(state.daemon.is_none() && state.enabled && state.receipt.is_some());
        assert_eq!(fs::read_to_string(self.document()).unwrap(), expected);
    }
}

#[tokio::test]
async fn one_drained_replacement_changes_only_the_reviewed_pin_and_revision() {
    use quip_types::fault::{Action as Fault, Errno, FaultPlan};
    let test = PinnedDrain::new(PINNED).await;
    let manager = &test.fixture.manager;
    let initial = manager.status().await.unwrap().daemon.unwrap();
    let target = PINNED
        .replace("revision = 7", "revision = 8")
        .replace("context_tokens = 184320\n", "");
    let review = test.call(DrainAction::Review, None).await.unwrap();
    assert_eq!(review.settings_before, test.stamp);
    assert_eq!(review.settings_target.revision, 8);
    assert_eq!(
        review.settings_target.digest,
        ownership::hash(target.as_bytes())
    );
    assert_eq!(review.unpin_context, Some(184320));
    assert_eq!(review.candidate_sha256, ownership::hash(CANDIDATE));
    assert_eq!(test.proof().await, review.drain_proof);
    let plain = drain_call(
        &test.fixture,
        test.id,
        &test.path,
        DrainAction::Review,
        None,
    )
    .await
    .unwrap();
    assert_eq!(plain.settings_before, plain.settings_target);
    assert_ne!(plain.drain_proof, review.drain_proof);
    let proof = Some(review.drain_proof.as_str());
    assert!(
        drain_call(
            &test.fixture,
            test.id,
            &test.path,
            DrainAction::Install,
            proof
        )
        .await
        .is_err()
    );
    assert!(
        test.call(DrainAction::Install, Some(&plain.drain_proof))
            .await
            .is_err()
    );
    let lock = test.store.lock_activation().unwrap();
    assert!(matches!(
        test.call(DrainAction::Install, proof).await,
        Err(ServiceError::Busy(_))
    ));
    drop(lock);
    assert_eq!(test.store.load().unwrap().stamp, test.stamp);
    assert!(test.fixture.daemon.state.lock().unwrap().actions.is_empty());

    for (point, expected) in [
        ("settings.write.before_rename/settings.toml", PINNED),
        ("settings.write.after_rename/settings.toml", target.as_str()),
    ] {
        let guard = FaultPlan::new()
            .at(point, Fault::Error(Errno::Enospc))
            .scoped(&test.fixture.daemon.layout.identity.config)
            .install();
        let failure = test.call(DrainAction::Install, proof).await;
        drop(guard);
        assert!(matches!(failure, Err(ServiceError::Invalid(_))));
        test.offline(expected);
        assert!(test.call(DrainAction::Activate, proof).await.is_err());
        assert!(test.call(DrainAction::Cancel, proof).await.is_err());
        // A different document at the same revision never gets replaced.
        let changed = format!("{expected}# another writer\n");
        fs::write(test.document(), &changed).unwrap();
        assert!(test.call(DrainAction::Install, proof).await.is_err());
        test.offline(&changed);
        fs::write(test.document(), expected).unwrap();
    }
    for _ in 0..2 {
        handover::FAIL_SETTINGS_SYNC.set(true);
        let result = test.call(DrainAction::Install, proof).await;
        assert!(matches!(result, Err(ServiceError::Io(_))));
        assert!(!handover::FAIL_SETTINGS_SYNC.get());
        test.offline(&target);
    }
    let ready = test.call(DrainAction::Install, proof).await.unwrap();
    assert_eq!(ready.drain_proof, review.drain_proof);
    assert_eq!(ready.status.pending.as_deref(), Some("awaiting_activation"));
    assert_eq!(
        manager.status().await.unwrap().pending,
        ready.status.pending
    );
    assert_eq!(test.store.load().unwrap().stamp, review.settings_target);
    fs::write(test.document(), PINNED).unwrap();
    for action in [
        DrainAction::Install,
        DrainAction::Activate,
        DrainAction::Cancel,
    ] {
        assert!(test.call(action, proof).await.is_err());
    }
    assert!(test.fixture.daemon.state.lock().unwrap().daemon.is_none());
    fs::write(test.document(), &target).unwrap();
    let active = test.call(DrainAction::Activate, proof).await.unwrap();
    let new = active.status.daemon.unwrap();
    assert_ne!(initial, new);
    let applied = test
        .store
        .load_applied(&manager.spec.paths.state)
        .unwrap()
        .unwrap();
    assert_eq!(applied.daemon, new);
    assert!(!applied.has_overrides);
    assert_eq!(applied.captured, Some(review.settings_target));
    assert_eq!(fs::read_to_string(test.document()).unwrap(), target);
    let actions = &test.fixture.daemon.state.lock().unwrap().actions;
    assert!(matches!(actions.as_slice(), [
        Action::Prepare(prepared), Action::Commit(committed), Action::Start(bytes)
    ] if prepared == committed && prepared.instance_id == initial.instance_id && bytes.as_slice() == CANDIDATE));
}

#[tokio::test]
async fn drained_preflight_refuses_stale_stamps_wrong_pins_and_invalid_unpinned_profiles() {
    let test = PinnedDrain::new(PINNED).await;
    let mut revision = test.stamp.clone();
    revision.revision += 1;
    let mut digest = test.stamp.clone();
    digest.digest = "0".repeat(64);
    for edit in [
        DrainUnpin {
            context_tokens: 184_319,
            ..test.edit()
        },
        DrainUnpin {
            expected: &revision,
            ..test.edit()
        },
        DrainUnpin {
            expected: &digest,
            ..test.edit()
        },
    ] {
        assert!(
            request_drain(
                &test.fixture,
                test.id,
                &test.path,
                DrainAction::Review,
                None,
                Some(edit)
            )
            .await
            .is_err()
        );
    }
    let proof = test.proof().await;
    test.fixture
        .daemon
        .state
        .lock()
        .unwrap()
        .fail_unpinned_preflight = true;
    assert!(test.call(DrainAction::Install, Some(&proof)).await.is_err());
    assert!(test.fixture.daemon.state.lock().unwrap().actions.is_empty());
    assert!(
        ownership::read_update(&test.fixture.daemon.layout)
            .unwrap()
            .is_none()
    );
    assert!(
        !test
            .fixture
            .manager
            .spec
            .paths
            .config
            .join("pending-update.json")
            .exists()
    );
    assert_eq!(test.store.load().unwrap().stamp, test.stamp);
    let invalid =
        PinnedDrain::new(&PINNED.replace("output_tokens = 8192", "output_tokens = 32768")).await;
    assert!(invalid.call(DrainAction::Review, None).await.is_err());
    assert!(
        invalid
            .fixture
            .daemon
            .state
            .lock()
            .unwrap()
            .actions
            .is_empty()
    );
}

#[tokio::test]
async fn untouched_unpin_can_only_be_cancelled_against_the_original_settings() {
    let test = PinnedDrain::new(PINNED).await;
    let token = test.proof().await;
    let proof = Some(token.as_str());
    test.fixture.daemon.state.lock().unwrap().busy = true;
    assert!(matches!(
        test.call(DrainAction::Install, proof).await,
        Err(ServiceError::Busy(_))
    ));
    test.fixture.daemon.state.lock().unwrap().busy = false;
    fs::write(test.document(), format!("{PINNED}# intervening edit\n")).unwrap();
    assert!(test.call(DrainAction::Cancel, proof).await.is_err());
    fs::write(test.document(), PINNED).unwrap();
    assert!(
        drain_call(
            &test.fixture,
            test.id,
            &test.path,
            DrainAction::Cancel,
            proof
        )
        .await
        .is_err()
    );
    let cancelled = test.call(DrainAction::Cancel, proof).await.unwrap();
    assert_eq!(cancelled.status.generation, 1);
    assert_eq!(test.store.load().unwrap().stamp, test.stamp);
    assert_eq!(test.fixture.manifest().version, 1);
    assert!(
        ownership::read_update(&test.fixture.daemon.layout)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn drained_generation_cannot_roll_back_to_the_pre_migration_executable() {
    let (fixture, id, path, proof) = drain_fixture().await;
    migrate(&fixture, id, &path, &proof, false).await.unwrap();
    migrate(&fixture, id, &path, &proof, true).await.unwrap();
    // No live child can be the reason for refusing this rollback.
    fixture.daemon.state.lock().unwrap().daemon = None;
    let before = fixture.manifest();
    assert_eq!(before.drained_generation, Some(before.generation));
    let layout = &fixture.daemon.layout;
    let unit = fs::read(&layout.identity.registration).unwrap();
    let error = fixture.manager.rollback().await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("a drained migration requires forward recovery")
    );
    assert_eq!(fixture.manifest(), before);
    assert_eq!(fs::read(&layout.identity.registration).unwrap(), unit);
    for (version, drained_generation) in [(1, Some(2)), (2, None), (2, Some(3))] {
        let malformed = Manifest {
            version,
            drained_generation,
            ..before.clone()
        };
        assert!(ownership::validate(layout, &malformed).is_err());
    }
}

#[tokio::test]
async fn missing_drain_receipt_keeps_original_pin_ticket_and_approval() {
    let test = PinnedDrain::new(PINNED).await;
    let token = test.proof().await;
    let proof = Some(token.as_str());
    test.fixture.daemon.state.lock().unwrap().busy = true;
    assert!(matches!(
        test.call(DrainAction::Install, proof).await,
        Err(ServiceError::Busy(_))
    ));
    let layout = &test.fixture.daemon.layout;
    let mut pending = test.fixture.manifest();
    let live = test
        .fixture
        .daemon
        .state
        .lock()
        .unwrap()
        .daemon
        .take()
        .unwrap();
    pending.operation_before = Some(pending.current.clone());
    pending.shutdown_ticket = Some(ShutdownTicket::new(&live, false));
    pending.pending = Some("stopping".into());
    ownership::save(layout, &pending).unwrap();
    let error = test.call(DrainAction::Install, proof).await.err().unwrap();
    assert!(
        error
            .to_string()
            .contains("drain lacks a verified stopped receipt")
    );
    assert_eq!(test.fixture.manifest(), pending);
    assert!(test.call(DrainAction::Cancel, proof).await.is_err());
    assert!(test.call(DrainAction::Activate, proof).await.is_err());
    assert!(ownership::read_update(layout).unwrap().is_some());
    assert_eq!(test.store.load().unwrap().stamp, test.stamp);
}

impl PinnedDrain {
    async fn recover(
        &self,
        manager: &ServiceManager,
        kind: RecoveryKind,
        proof: &str,
        approval: CommandId,
        expected: Option<&str>,
    ) -> ServiceResult<DrainResponse> {
        let source = &manager.spec.executable;
        let digest = ownership::hash(&fs::read(source)?);
        manager
            .update_drained_from(
                DrainRequest {
                    approval,
                    digest: &digest,
                    launcher: &self.path,
                    action: if expected.is_some() {
                        DrainAction::Install
                    } else {
                        DrainAction::Review
                    },
                    expected,
                    unpin: None,
                    recovery: Some(DrainRecovery {
                        kind,
                        prior: self.id,
                        proof,
                    }),
                },
                source,
                |_| panic!("recovery must not change settings"),
                |candidate, _| {
                    assert!(kind == RecoveryKind::Repair);
                    assert!(crate::StateGuard::acquire(&manager.spec.paths).is_err());
                    let temp = self.path.with_extension("link");
                    std::os::unix::fs::symlink(candidate, &temp)?;
                    fs::rename(temp, &self.path)
                },
            )
            .await
    }
}

#[tokio::test]
async fn recovery_retires_only_the_unresolved_ticket_and_keeps_the_original_inhibited() {
    for (phase, inhibited, survived) in [
        ("stopping", false, None),
        ("stopping", false, Some(ShutdownPhase::Draining)),
        ("stopping", true, Some(ShutdownPhase::Prepared)),
        ("committing_stop", true, Some(ShutdownPhase::Committed)),
        ("committing_stop", true, Some(ShutdownPhase::Failed)),
        ("committing_stop", true, None),
    ] {
        let test = PinnedDrain::new(PINNED).await;
        let manager = &test.fixture.manager;
        let layout = &test.fixture.daemon.layout;
        let proof = test.proof().await;
        test.fixture.daemon.state.lock().unwrap().busy = true;
        assert!(test.call(DrainAction::Install, Some(&proof)).await.is_err());
        let before = test.fixture.manifest();
        let live = test
            .fixture
            .daemon
            .state
            .lock()
            .unwrap()
            .daemon
            .take()
            .unwrap();
        let ticket = ShutdownTicket::new(&live, false);
        let mut pending = before.clone();
        pending.operation_before = Some(before.current.clone());
        pending.pending = Some(phase.into());
        pending.shutdown_ticket = Some(ticket.clone());
        pending.current.inhibited = inhibited;
        ownership::save(layout, &pending).unwrap();

        let id = CommandId::new();
        let archive = layout.directory.join(format!("recovery-{id}.json"));
        let receipt_file = layout.identity.state.join("shutdown-receipt.json");
        let write_receipt = |phase| {
            let operation = ShutdownOperation {
                phase,
                ticket: ticket.clone(),
                reason: None,
            };
            let bytes = serde_json::to_vec_pretty(&serde_json::json!({
                "version": 1, "identity": live.identity, "operation": operation,
            }))
            .unwrap();
            fs::write(&receipt_file, &bytes).unwrap();
            fs::set_permissions(&receipt_file, fs::Permissions::from_mode(0o600)).unwrap();
            test.fixture.daemon.state.lock().unwrap().receipt = Some(operation);
            bytes
        };
        let clear_receipt = || {
            fs::remove_file(&receipt_file).unwrap();
            test.fixture.daemon.state.lock().unwrap().receipt = None;
        };
        let previous = survived.map(write_receipt);
        let kind = RecoveryKind::Abandon;
        let review = test.recover(manager, kind, &proof, id, None).await.unwrap();
        let token = review.recovery_proof.unwrap();
        assert!(!archive.exists());
        assert_eq!(test.fixture.manifest(), pending);
        assert!(
            test.recover(manager, kind, "wrong", id, None)
                .await
                .is_err()
        );
        assert!(
            test.recover(manager, kind, &proof, test.id, None)
                .await
                .is_err()
        );
        assert!(
            test.recover(manager, kind, &proof, id, Some("wrong"))
                .await
                .is_err()
        );
        if let Some(bytes) = &previous {
            // A semantically identical receipt with different bytes, or a
            // disappearing earlier phase, invalidates the reviewed proof.
            let mut changed = bytes.clone();
            changed.push(b'\n');
            fs::write(&receipt_file, changed).unwrap();
            assert!(
                test.recover(manager, kind, &proof, id, Some(&token))
                    .await
                    .is_err()
            );
            clear_receipt();
            assert!(
                test.recover(manager, kind, &proof, id, Some(&token))
                    .await
                    .is_err()
            );
        }
        write_receipt(ShutdownPhase::Stopped);
        assert!(test.recover(manager, kind, &proof, id, None).await.is_err());
        assert!(
            test.recover(manager, kind, &proof, id, Some(&token))
                .await
                .is_err()
        );
        clear_receipt();
        if let Some(phase) = survived {
            write_receipt(phase);
        }
        let guard = crate::StateGuard::acquire(&manager.spec.paths).unwrap();
        assert!(
            test.recover(manager, kind, &proof, id, Some(&token))
                .await
                .is_err()
        );
        drop(guard);
        assert!(!archive.exists());
        for point in 1..=4 {
            handover::RECOVERY_AT.set(point);
            assert!(
                test.recover(manager, kind, &proof, id, Some(&token))
                    .await
                    .is_err()
            );
            assert_eq!(handover::RECOVERY_AT.get(), 0);
            assert!(test.call(DrainAction::Install, Some(&proof)).await.is_err());
            assert!(manager.start().await.is_err());
            assert!(manager.update().await.is_err());
            assert!(ownership::read_update(layout).unwrap().is_some());
            assert_eq!(test.store.load().unwrap().stamp, test.stamp);
        }
        let status = test
            .recover(manager, kind, &proof, id, Some(&token))
            .await
            .unwrap()
            .status;
        assert!(status.inhibited && status.enabled && status.daemon.is_none());
        let mut retained = before;
        retained.current.inhibited = true;
        assert_eq!(test.fixture.manifest(), retained);
        assert_eq!(fs::read(&test.path).unwrap(), BEFORE);
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&archive).unwrap()).unwrap();
        assert_eq!(saved["owner"], serde_json::to_value(&pending).unwrap());
        assert_eq!(
            saved
                .get("receipt")
                .and_then(|text| text.as_str())
                .map(str::as_bytes),
            previous.as_deref()
        );
        assert_eq!(fs::read(&receipt_file).ok(), previous);
        let queue = crate::update_queue::UpdateQueue::open(&manager.spec.paths)
            .unwrap()
            .unwrap();
        assert!(!queue.has_pending().unwrap());
        assert_eq!(queue.stamp().unwrap(), Some(id));
        assert!(ownership::read_update(layout).unwrap().is_none());
        let active = manager.start().await.unwrap();
        assert_ne!(active.daemon.unwrap().instance_id, ticket.instance_id);
        assert_eq!(active.executable, Some(retained.current.executable));
        assert_eq!(test.store.load().unwrap().stamp, test.stamp);
    }
}

#[tokio::test]
async fn interrupted_forward_repair_keeps_later_writes_and_requires_its_own_activation() {
    let test = PinnedDrain::new(PINNED).await;
    let manager = &test.fixture.manager;
    let layout = &test.fixture.daemon.layout;
    let proof = test.proof().await;
    test.call(DrainAction::Install, Some(&proof)).await.unwrap();
    let stamp = test.store.load().unwrap().stamp;
    test.fixture.daemon.state.lock().unwrap().fail_candidate = true;
    assert!(
        test.call(DrainAction::Activate, Some(&proof))
            .await
            .is_err()
    );
    let failed = test.fixture.manifest();
    assert_eq!(failed.pending.as_deref(), Some("starting"));

    let db = manager.spec.paths.database();
    let request = CommandRequest::new(Command::CreateSession {
        id: SessionId::new(),
        branch_id: BranchId::new(),
        parent_id: None,
        cwd: "/".into(),
        name: "After failure".into(),
        environment: None,
        tools: None,
    });
    let receipt = quip_store::Store::open(&db)
        .unwrap()
        .execute(&request, 1)
        .unwrap();
    let mut spec = manager.spec.clone();
    spec.executable = spec.home.join("repair");
    fs::write(&spec.executable, BEFORE).unwrap();
    fs::set_permissions(&spec.executable, fs::Permissions::from_mode(0o700)).unwrap();
    let fixed = ServiceManager::new(spec, test.fixture.daemon.clone())
        .unwrap()
        .with_lifecycle(test.fixture.daemon.clone());
    let id = CommandId::new();
    let kind = RecoveryKind::Repair;
    assert!(test.recover(manager, kind, &proof, id, None).await.is_err());
    assert!(test.recover(&fixed, kind, &proof, id, None).await.is_err());
    fs::write(&fixed.spec.executable, b"compatible repair").unwrap();
    let review = test.recover(&fixed, kind, &proof, id, None).await.unwrap();
    let token = review.recovery_proof.unwrap();
    assert_eq!(test.fixture.manifest(), failed);
    assert!(
        test.recover(&fixed, kind, &proof, id, Some(&proof))
            .await
            .is_err()
    );
    assert!(
        test.recover(&fixed, kind, &proof, CommandId::new(), Some(&token))
            .await
            .is_err()
    );
    test.fixture.daemon.state.lock().unwrap().fail_reload = true;
    assert!(
        test.recover(&fixed, kind, &proof, id, Some(&token))
            .await
            .is_err()
    );
    let partial = test.fixture.manifest();
    assert_eq!(partial.pending.as_deref(), Some("installing"));
    assert_eq!(partial.generation, failed.generation + 1);
    assert_eq!(partial.drained_generation, Some(partial.generation));
    assert_eq!(partial.previous.as_ref(), Some(&failed.current));
    assert_eq!(
        fs::read_link(&test.path).unwrap(),
        failed.current.executable
    );
    assert!(
        test.call(DrainAction::Activate, Some(&proof))
            .await
            .is_err()
    );
    assert!(manager.update().await.is_err());
    let published = test
        .recover(&fixed, kind, &proof, id, Some(&token))
        .await
        .unwrap();
    assert_eq!(
        published.status.pending.as_deref(),
        Some("awaiting_activation")
    );
    assert_eq!(published.recovery_proof.as_deref(), Some(token.as_str()));
    assert_eq!(
        fs::read_link(&test.path).unwrap(),
        partial.current.executable
    );
    let archive = layout.directory.join(format!("recovery-{id}.json"));
    let image = fs::read(&archive).unwrap();
    let activate = |expected| {
        fixed.update_drained_from(
            DrainRequest {
                approval: id,
                digest: &review.candidate_sha256,
                launcher: &test.path,
                action: DrainAction::Activate,
                expected: Some(expected),
                unpin: None,
                recovery: None,
            },
            &fixed.spec.executable,
            |_| panic!("unexpected unpin"),
            |_, _| panic!("unexpected publication"),
        )
    };
    assert!(activate(&proof).await.is_err());
    fs::write(&archive, b"{}").unwrap();
    assert!(activate(&token).await.is_err());
    fs::write(&archive, image).unwrap();
    let original = db.with_extension("original");
    fs::rename(&db, &original).unwrap();
    fs::copy(&original, &db).unwrap();
    assert!(activate(&token).await.is_err());
    fs::rename(&original, &db).unwrap();
    let active = activate(&token).await.unwrap().status;
    assert!(active.enabled && !active.inhibited);
    assert_eq!(active.manager_state, ManagerState::Running);
    assert_eq!(active.executable, Some(partial.current.executable));
    assert!(fixed.rollback().await.is_err());
    assert_eq!(test.store.load().unwrap().stamp, stamp);
    let applied = test
        .store
        .load_applied(&layout.identity.state)
        .unwrap()
        .unwrap();
    assert_eq!(applied.captured, Some(stamp));
    assert_eq!(Some(applied.daemon), active.daemon);
    assert_eq!(fs::read(&failed.current.executable).unwrap(), CANDIDATE);
    assert_eq!(
        quip_store::Store::open(&db)
            .unwrap()
            .replay_command(&request)
            .unwrap(),
        Some(receipt)
    );
    let queue = crate::update_queue::UpdateQueue::open(&manager.spec.paths)
        .unwrap()
        .unwrap();
    assert!(!queue.has_pending().unwrap());
    assert_eq!(queue.stamp().unwrap(), Some(id));
    assert!(ownership::read_update(layout).unwrap().is_none());
}

#[tokio::test]
async fn interrupted_retry_delay_recovery_never_stops_or_disables_a_unit() {
    for kind in [RecoveryKind::Abandon, RecoveryKind::Repair] {
        let test = PinnedDrain::new(PINNED).await;
        let daemon = &test.fixture.daemon;
        let layout = &daemon.layout;
        let proof = test.proof().await;
        let mut spec = test.fixture.manager.spec.clone();
        if kind == RecoveryKind::Abandon {
            daemon.state.lock().unwrap().busy = true;
            assert!(test.call(DrainAction::Install, Some(&proof)).await.is_err());
            let live = daemon.state.lock().unwrap().daemon.take().unwrap();
            let mut pending = test.fixture.manifest();
            pending.pending = Some("stopping".into());
            pending.operation_before = Some(pending.current.clone());
            pending.shutdown_ticket = Some(ShutdownTicket::new(&live, false));
            ownership::save(layout, &pending).unwrap();
        } else {
            test.call(DrainAction::Install, Some(&proof)).await.unwrap();
            daemon.state.lock().unwrap().fail_candidate = true;
            assert!(
                test.call(DrainAction::Activate, Some(&proof))
                    .await
                    .is_err()
            );
            spec.executable = spec.home.join("repair");
            fs::write(&spec.executable, b"forward fix").unwrap();
            fs::set_permissions(&spec.executable, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let manager = ServiceManager::new(spec, daemon.clone())
            .unwrap()
            .with_lifecycle(daemon.clone());
        let owner = test.fixture.manifest();
        let unit = &layout.identity.registration;
        let id = CommandId::new();
        {
            let mut state = daemon.state.lock().unwrap();
            state.actions.clear();
            state.retry_delay = true;
        }
        assert!(matches!(
            manager.status().await,
            Err(ServiceError::ManagerTransition(_))
        ));
        let review = test
            .recover(&manager, kind, &proof, id, None)
            .await
            .unwrap();
        assert_eq!(review.status.manager_state, ManagerState::Restarting);
        let token = review.recovery_proof.unwrap();
        let apply = || test.recover(&manager, kind, &proof, id, Some(&token));
        let lock = crate::StateGuard::acquire(&manager.spec.paths).unwrap();
        assert!(apply().await.is_err());
        drop(lock);
        daemon.state.lock().unwrap().poll_fault = Some((0, PollFault::Pid));
        assert!(apply().await.is_err());
        assert!(daemon.state.lock().unwrap().poll_fault.is_none());
        daemon.state.lock().unwrap().drop_in = true;
        assert!(apply().await.is_err());
        daemon.state.lock().unwrap().drop_in = false;
        fs::write(unit, b"override").unwrap();
        assert!(apply().await.is_err());
        fs::write(unit, &owner.current.contents).unwrap();
        assert!(
            !layout
                .directory
                .join(format!("recovery-{id}.json"))
                .exists()
        );
        assert!(daemon.state.lock().unwrap().pause_changes.is_empty());

        daemon.state.lock().unwrap().interrupt_reload = Some(true);
        assert!(apply().await.is_err());
        assert_eq!(test.fixture.manifest(), owner);
        let paused = fs::read_to_string(unit).unwrap();
        assert!(paused.starts_with(&owner.current.contents));
        assert!(paused.contains(&format!("# Quip recovery {id}")));
        assert_eq!(daemon.state.lock().unwrap().pause_changes, [true]);
        assert!(
            test.recover(&manager, kind, &proof, id, Some("wrong"))
                .await
                .is_err()
        );
        fs::write(unit, format!("{paused}# another writer\n")).unwrap();
        assert!(apply().await.is_err());
        assert_eq!(daemon.state.lock().unwrap().pause_changes, [true]);
        fs::write(unit, paused).unwrap();

        daemon.state.lock().unwrap().interrupt_reload = Some(false);
        assert!(apply().await.is_err());
        assert_eq!(test.fixture.manifest(), owner);
        assert_eq!(fs::read_to_string(unit).unwrap(), owner.current.contents);
        assert_eq!(
            daemon.state.lock().unwrap().pause_changes,
            [true, true, false]
        );

        let result = apply().await.unwrap().status;
        assert_eq!(result.manager_state, ManagerState::Stopped);
        assert!(result.enabled && result.inhibited && result.daemon.is_none());
        if kind == RecoveryKind::Repair {
            assert_eq!(result.generation, owner.generation + 1);
            assert_eq!(result.pending.as_deref(), Some("awaiting_activation"));
        } else {
            assert_eq!(result.generation, owner.generation);
            assert!(result.pending.is_none());
            assert_eq!(fs::read_to_string(unit).unwrap(), owner.current.contents);
        }
        let state = daemon.state.lock().unwrap();
        assert!(state.enabled && state.actions.is_empty() && !state.loaded_pause);
    }
}

#[tokio::test]
async fn interrupted_install_pauses_only_the_approved_previous_unit() {
    let (fixture, id, path, proof) = drain_fixture().await;
    let daemon = &fixture.daemon;
    let original = fixture.manifest().current;
    let unit = &daemon.layout.identity.registration;
    let review = drain_call(&fixture, id, &path, DrainAction::Review, None)
        .await
        .unwrap();
    assert_eq!(proof, review.drain_proof);
    let install = || migrate(&fixture, id, &path, &proof, false);
    handover::RECOVERY_AT.set(5);
    assert!(install().await.is_err());
    assert_eq!(handover::RECOVERY_AT.get(), 0);
    let pending = fixture.manifest();
    assert_eq!(pending.generation, 2);
    assert_eq!(pending.pending.as_deref(), Some("installing"));
    assert_eq!(fs::read_to_string(unit).unwrap(), original.contents);
    daemon.state.lock().unwrap().actions.clear();
    daemon.reboot_into_retry();
    let paths = &fixture.manager.spec.paths;
    let journal = fs::read(paths.database()).unwrap();
    let settings = fs::read(paths.config.join("settings.toml")).unwrap();
    let unchanged = || {
        assert_eq!(fixture.manifest(), pending);
        assert_eq!(fs::read(&path).unwrap(), BEFORE);
        assert_eq!(fs::read(paths.database()).unwrap(), journal);
        assert_eq!(
            fs::read(paths.config.join("settings.toml")).unwrap(),
            settings
        );
        assert!(daemon.state.lock().unwrap().actions.is_empty());
    };
    assert!(fixture.manager.start().await.is_err());
    assert!(migrate(&fixture, id, &path, "wrong", false).await.is_err());
    // Race the final observation after the manager first reported a timer.
    for fault in [PollFault::Pid, PollFault::Job, PollFault::Edit] {
        daemon.state.lock().unwrap().poll_fault = Some((1, fault));
        assert!(install().await.is_err());
        assert!(daemon.state.lock().unwrap().poll_fault.is_none());
        if fault == PollFault::Edit {
            assert_eq!(fs::read(unit).unwrap(), b"another writer");
            fs::write(unit, &original.contents).unwrap();
        }
        assert_eq!(fs::read_to_string(unit).unwrap(), original.contents);
        unchanged();
    }
    daemon.state.lock().unwrap().fail_before_reload = Some(true);
    assert!(install().await.is_err());
    let paused = fs::read_to_string(unit).unwrap();
    assert!(paused.starts_with(&original.contents));
    assert_eq!(
        review.pause_sha256,
        Some(ownership::hash(paused.as_bytes()))
    );
    assert!(!daemon.state.lock().unwrap().loaded_pause);
    unchanged();

    for fault in [PollFault::Stale, PollFault::Policy, PollFault::Job] {
        daemon.state.lock().unwrap().reload_fault = Some((true, fault));
        assert!(install().await.is_err());
        assert_eq!(fs::read_to_string(unit).unwrap(), paused);
        assert_eq!(
            daemon.state.lock().unwrap().loaded.as_ref(),
            Some(&original.executable)
        );
        unchanged();
    }
    {
        let mut state = daemon.state.lock().unwrap();
        state.retry_delay = true;
        state.retry_polls = 7;
    }
    handover::EXPIRE_RETRY.set(true);
    assert!(matches!(install().await, Err(ServiceError::Busy(_))));
    assert!(!handover::EXPIRE_RETRY.get());
    assert_eq!(fs::read_to_string(unit).unwrap(), paused);
    unchanged();

    // The timer survives the reload. The restore must wait through multiple
    // observations and then survive a failure before the next reload.
    daemon.state.lock().unwrap().fail_before_reload = Some(false);
    assert!(install().await.is_err());
    assert_eq!(daemon.state.lock().unwrap().retry_polls, 0);
    assert!(daemon.state.lock().unwrap().loaded_pause);
    assert_eq!(fs::read_to_string(unit).unwrap(), original.contents);
    unchanged();
    daemon.state.lock().unwrap().reload_fault = Some((false, PollFault::Stale));
    assert!(install().await.is_err());
    assert!(!daemon.state.lock().unwrap().loaded_pause);
    unchanged();
    for fault in [PollFault::Policy, PollFault::Job] {
        daemon.reboot_into_retry();
        daemon.state.lock().unwrap().reload_fault = Some((false, fault));
        assert!(install().await.is_err());
        assert_eq!(fs::read_to_string(unit).unwrap(), original.contents);
        assert!(!daemon.state.lock().unwrap().loaded_pause);
        unchanged();
    }
    // A queued job or changed bytes even after a clean first observation
    // also block the final switch to the new registration.
    for fault in [PollFault::Job, PollFault::Edit] {
        daemon.state.lock().unwrap().poll_fault = Some((1, fault));
        assert!(install().await.is_err());
        assert!(daemon.state.lock().unwrap().poll_fault.is_none());
        if fault == PollFault::Edit {
            assert_eq!(fs::read(unit).unwrap(), b"another writer");
            fs::write(unit, &original.contents).unwrap();
        }
        unchanged();
    }
    let installed = install().await.unwrap();
    assert!(installed.enabled && installed.inhibited && installed.daemon.is_none());
    assert_eq!(installed.pending.as_deref(), Some("awaiting_activation"));
    assert_eq!(fs::read_to_string(unit).unwrap(), pending.current.contents);
    assert_eq!(
        daemon.state.lock().unwrap().loaded.as_ref(),
        Some(&pending.current.executable)
    );
    assert!(daemon.state.lock().unwrap().actions.is_empty());
    migrate(&fixture, id, &path, &proof, true).await.unwrap();
}

#[tokio::test]
async fn a_stopped_repair_review_covers_reboots_during_transfer_and_publication() {
    let test = PinnedDrain::new(PINNED).await;
    let daemon = &test.fixture.daemon;
    let layout = &daemon.layout;
    let proof = test.proof().await;
    test.call(DrainAction::Install, Some(&proof)).await.unwrap();
    daemon.state.lock().unwrap().fail_candidate = true;
    assert!(
        test.call(DrainAction::Activate, Some(&proof))
            .await
            .is_err()
    );
    let failed = test.fixture.manifest();
    let mut spec = test.fixture.manager.spec.clone();
    spec.executable = spec.home.join("repair");
    fs::write(&spec.executable, b"compatible repair").unwrap();
    fs::set_permissions(&spec.executable, fs::Permissions::from_mode(0o700)).unwrap();
    let fixed = ServiceManager::new(spec, daemon.clone())
        .unwrap()
        .with_lifecycle(daemon.clone());
    let id = CommandId::new();
    let kind = RecoveryKind::Repair;
    let review = test.recover(&fixed, kind, &proof, id, None).await.unwrap();
    assert_eq!(review.status.manager_state, ManagerState::Stopped);
    let token = review.recovery_proof.unwrap();
    let apply = || test.recover(&fixed, kind, &proof, id, Some(&token));
    daemon.state.lock().unwrap().actions.clear();
    let settings = fs::read(test.document()).unwrap();
    let journal = fs::read(fixed.spec.paths.database()).unwrap();
    let unit = &layout.identity.registration;
    for boundary in [1, 2, 3, 5] {
        handover::RECOVERY_AT.set(boundary);
        assert!(apply().await.is_err());
        assert_eq!(handover::RECOVERY_AT.get(), 0);
        assert_eq!(fs::read_to_string(unit).unwrap(), failed.current.contents);
        assert_eq!(
            fs::read_link(&test.path).unwrap(),
            failed.current.executable
        );
        assert_eq!(fs::read(test.document()).unwrap(), settings);
        assert_eq!(fs::read(fixed.spec.paths.database()).unwrap(), journal);
        daemon.reboot_into_retry();
        assert!(fixed.start().await.is_err());
        assert!(
            test.call(DrainAction::Activate, Some(&proof))
                .await
                .is_err()
        );
        assert!(
            test.recover(&fixed, kind, &proof, id, Some(&proof))
                .await
                .is_err()
        );
    }
    let installing = test.fixture.manifest();
    assert_eq!(installing.pending.as_deref(), Some("installing"));
    assert_eq!(installing.generation, 3);
    daemon.state.lock().unwrap().interrupt_reload = Some(true);
    assert!(apply().await.is_err());
    assert_eq!(test.fixture.manifest(), installing);
    let paused = fs::read_to_string(unit).unwrap();
    assert_eq!(
        review.pause_sha256,
        Some(ownership::hash(paused.as_bytes()))
    );
    assert!(paused.starts_with(&failed.current.contents));
    assert_eq!(
        daemon.state.lock().unwrap().loaded.as_ref(),
        Some(&failed.current.executable)
    );
    daemon.state.lock().unwrap().interrupt_reload = Some(false);
    assert!(apply().await.is_err());
    assert_eq!(fs::read_to_string(unit).unwrap(), failed.current.contents);
    assert_eq!(test.fixture.manifest(), installing);
    let published = apply().await.unwrap();
    assert_eq!(published.recovery_proof.as_deref(), Some(token.as_str()));
    assert_eq!(
        published.status.pending.as_deref(),
        Some("awaiting_activation")
    );
    assert!(published.status.enabled && published.status.inhibited);
    assert_eq!(
        fs::read_to_string(unit).unwrap(),
        installing.current.contents
    );
    assert_eq!(
        fs::read_link(&test.path).unwrap(),
        installing.current.executable
    );
    assert_eq!(fs::read(test.document()).unwrap(), settings);
    assert_eq!(fs::read(fixed.spec.paths.database()).unwrap(), journal);
    let state = daemon.state.lock().unwrap();
    assert!(state.actions.is_empty());
    assert_eq!(state.loaded.as_ref(), Some(&installing.current.executable));
    assert_eq!(
        state.pause_changes,
        [true, false, true, false, true, true, false]
    );
}

#[tokio::test]
async fn earlier_decisions_round_trip_without_new_pause_authority() {
    let (fixture, id, path, proof) = drain_fixture().await;
    let daemon = &fixture.daemon;
    let layout = &daemon.layout;
    let unit = &layout.identity.registration;
    let original = fixture.manifest().current;
    let review = drain_call(&fixture, id, &path, DrainAction::Review, None)
        .await
        .unwrap();
    handover::RECOVERY_AT.set(5);
    assert!(migrate(&fixture, id, &path, &proof, false).await.is_err());
    assert_eq!(handover::RECOVERY_AT.get(), 0);
    let marker = ownership::read_update(layout).unwrap().unwrap();
    let current = serde_json::to_string(&marker).unwrap();
    assert_eq!(ownership::hash(current.as_bytes()), proof);
    // Recreate a reservation and marker as written by a stopped-only build.
    let omitted = format!(r#","pause_sha256":"{}""#, review.pause_sha256.unwrap());
    let historical = current.replace(&omitted, "");
    assert_ne!(historical, current);
    let old: PendingUpdate = serde_json::from_str(&historical).unwrap();
    assert_eq!(serde_json::to_string(&old).unwrap(), historical);
    ownership::save_update(layout, &old).unwrap();
    let queue = layout.identity.config.join("pending-update.json");
    let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&queue).unwrap()).unwrap();
    assert_eq!(record["decision"], current);
    record["decision"] = historical.clone().into();
    fs::write(queue, serde_json::to_vec(&record).unwrap()).unwrap();
    let prior = ownership::hash(historical.as_bytes());
    daemon.reboot_into_retry();
    for token in [&proof, &prior] {
        assert!(migrate(&fixture, id, &path, token, false).await.is_err());
        assert_eq!(fs::read_to_string(unit).unwrap(), original.contents);
        assert!(daemon.state.lock().unwrap().pause_changes.is_empty());
    }
    daemon.state.lock().unwrap().retry_delay = false;
    let result = drain_call(&fixture, id, &path, DrainAction::Install, Some(&prior))
        .await
        .unwrap();
    assert_eq!(result.drain_proof, prior);
    assert!(result.pause_sha256.is_none());
    assert!(result.status.inhibited && result.status.enabled);
}
