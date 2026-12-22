use super::*;

#[test]
fn state_guard_releases_the_lock_while_a_duplicate_descriptor_is_open() {
    let root = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    let guard = StateGuard::acquire(&paths).unwrap();
    let inherited = guard._lock.file.try_clone().unwrap();
    assert!(StateGuard::acquire(&paths).is_err());

    drop(guard);
    let next = StateGuard::acquire(&paths).unwrap();

    drop(inherited);
    assert!(StateGuard::acquire(&paths).is_err());
    drop(next);
}

#[test]
fn complete_marker_still_requires_lock_and_directory_sync_before_binding() {
    let root = tempfile::tempdir().unwrap();
    let mut lock = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(root.path().join("daemon.lock"))
        .unwrap();
    // Simulate a process that wrote all bytes but stopped before either fsync.
    lock.write_all(LOCK_OWNER).unwrap();
    let mut synced_directory = Vec::new();
    persist_lock_owner(&mut lock, root.path(), LOCK_OWNER, &mut |file| {
        synced_directory.push(file.metadata()?.is_dir());
        Ok(())
    })
    .unwrap();
    assert_eq!(synced_directory, [false, true]);
}

#[test]
fn persists_each_ancestor_before_creating_the_next_directory() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("first");
    let second = first.join("second");
    let leaf = second.join("state");
    let mut synchronized = Vec::new();

    create_private_directories(&leaf, &mut |directory| {
        synchronized.push(directory.to_owned());
        if directory == root.path().parent().unwrap() {
            assert!(!first.exists());
        } else if directory == root.path() {
            assert!(first.is_dir());
            assert!(!second.exists());
        } else if directory == first {
            assert!(second.is_dir());
            assert!(!leaf.exists());
        } else {
            assert_eq!(directory, second);
            assert!(leaf.is_dir());
        }
        Ok(())
    })
    .unwrap();

    assert_eq!(
        synchronized,
        [root.path().parent().unwrap(), root.path(), &first, &second]
    );
    for directory in [&first, &second, &leaf] {
        assert_eq!(
            fs::metadata(directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}

#[test]
fn interrupted_parent_sync_is_retried_before_creating_descendants() {
    let root = tempfile::tempdir().unwrap();
    let ancestor = root.path().join("ancestor");
    let leaf = ancestor.join("state");
    let result = create_private_directories(&leaf, &mut |directory| {
        if directory == root.path() {
            return Err(io::Error::other("injected parent fsync failure"));
        }
        Ok(())
    });
    assert!(result.is_err());
    assert!(ancestor.is_dir());
    assert!(!leaf.exists());

    let mut synchronized = Vec::new();
    create_private_directories(&leaf, &mut |directory| {
        synchronized.push(directory.to_owned());
        if synchronized.len() == 1 {
            assert_eq!(directory, root.path());
            assert!(!leaf.exists());
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(synchronized, [root.path(), &ancestor]);
    assert!(leaf.is_dir());
}

/// Installations under one canonical temporary root, with a private home for
/// service registrations.
struct Installations {
    _root: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
}

impl Installations {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        let home = root.join("home");
        fs::create_dir(&home).unwrap();
        Self {
            _root: directory,
            root,
            home,
        }
    }

    fn paths(&self, state: &str, config: &str) -> RuntimePaths {
        RuntimePaths::new(self.root.join(state), self.root.join(config)).unwrap()
    }

    /// Directories bound by a daemon start, as canonical paths.
    fn bound(&self, state: &str, config: &str) -> RuntimePaths {
        let guard = StateGuard::acquire(&self.paths(state, config)).unwrap();
        guard.paths.clone()
    }

    fn options(&self) -> RebindOptions {
        RebindOptions {
            home: self.home.clone(),
            allow_empty_config: false,
            independent_copy: false,
            remove_stale_service: false,
            rewrite_worktrees: false,
        }
    }

    fn registration(&self, state: &Path) -> PathBuf {
        let platform = ServicePlatform::current();
        let id = service::service_id(
            InstallationName::Quip,
            rustix::process::geteuid().as_raw(),
            state,
        );
        service::unit_directory(platform, &self.home)
            .join(service::registration_name(platform, &id))
    }
}

/// Write `config/service/owner.json` as an installed service records it.
fn install_manifest(config: &Path, owner: &BoundPaths) {
    let service = config.join("service");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&service)
        .unwrap();
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(service.join("owner.json"))
        .unwrap();
    file.write_all(
        &serde_json::to_vec(&serde_json::json!({
            "application": "quip",
            "version": 1,
            "identity": {"state": owner.state, "config": owner.config},
        }))
        .unwrap(),
    )
    .unwrap();
}

fn install_registration(file: &Path) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, "fixture registration").unwrap();
}

/// Write a registration as Quip renders one, owner-only as Quip writes it.
fn install_rendered_registration(file: &Path, label: &str, program: &Path) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut registration = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(file)
        .unwrap();
    registration
        .write_all(
            service::registration_fixture(ServicePlatform::current(), label, program).as_bytes(),
        )
        .unwrap();
}

/// The label a registration file is named for.
fn service_label(file: &Path) -> String {
    file.file_stem().unwrap().to_str().unwrap().to_owned()
}

/// A service manager that records each command it is given and answers as
/// one with the service loaded, or not, would.
#[derive(Default)]
struct FakeManager {
    commands: std::sync::Mutex<Vec<Vec<String>>>,
    loaded: bool,
    /// Plist and program of a background job waiting to retry a failed launch.
    scheduled: Option<(PathBuf, PathBuf)>,
    /// The operation that fails, such as `bootout` or `disable`.
    failing: Option<&'static str>,
}

impl FakeManager {
    fn commands(&self) -> Vec<Vec<String>> {
        self.commands.lock().unwrap().clone()
    }
}

impl CommandRunner for FakeManager {
    fn run(&self, command: service::ManagerCommand) -> service::CommandFuture<'_> {
        let words: Vec<String> = std::iter::once(command.program.display().to_string())
            .chain(
                command
                    .arguments
                    .iter()
                    .map(|word| word.to_string_lossy().into_owned()),
            )
            .collect();
        self.commands.lock().unwrap().push(words.clone());
        let operation = words[1..]
            .iter()
            .find(|word| !word.starts_with("--"))
            .cloned()
            .unwrap_or_default();
        let output = |code, stderr: String| service::CommandOutput {
            code: Some(code),
            stdout: Vec::new(),
            stderr: stderr.into_bytes(),
        };
        let output = if self.failing == Some(operation.as_str()) {
            output(5, "failed".into())
        } else if operation == "print-disabled" {
            service::CommandOutput {
                stdout: b"disabled services = {\n}\n".to_vec(),
                ..output(0, String::new())
            }
        } else if operation == "print"
            && words[2].starts_with("user/")
            && let Some((file, program)) = &self.scheduled
        {
            service::CommandOutput {
                stdout: format!(
                    "\tpath = {}\n\tprogram = {}\n\tstate = spawn scheduled\n\tlast exit code = 1\n",
                    file.display(),
                    program.display()
                )
                .into_bytes(),
                ..output(0, String::new())
            }
        } else if operation == "print" && (!self.loaded || words[2].starts_with("user/")) {
            let label = words[2].rsplit('/').next().unwrap();
            output(
                113,
                format!("Could not find service \"{label}\" in domain for user gui: 501\n"),
            )
        } else if operation == "print" {
            let label = words[2].rsplit('/').next().unwrap();
            let platform = ServicePlatform::Launchd;
            let file = service::unit_directory(platform, &command.working_directory)
                .join(service::registration_name(platform, label));
            let program = service::registered_service(platform, &file)
                .unwrap()
                .unwrap()
                .program;
            service::CommandOutput {
                stdout: format!(
                    "\tpath = {}\n\tprogram = {}\n\tstate = not running\n",
                    file.display(),
                    program.display()
                )
                .into_bytes(),
                ..output(0, String::new())
            }
        } else {
            output(0, String::new())
        };
        Box::pin(async move { Ok(output) })
    }
}

/// What a service manager is asked to remove the service `label`.
fn removal_commands(label: &str, loaded: bool) -> Vec<Vec<String>> {
    let uid = rustix::process::geteuid().as_raw();
    let words = |words: &[&str]| words.iter().map(|word| (*word).to_owned()).collect();
    if cfg!(target_os = "macos") {
        let target = format!("gui/{uid}/{label}");
        let mut commands = vec![
            words(&["/bin/launchctl", "print-disabled", &format!("gui/{uid}")]),
            words(&["/bin/launchctl", "print", &target]),
        ];
        if loaded {
            commands.push(words(&["/bin/launchctl", "bootout", &target]));
        } else {
            commands.push(words(&[
                "/bin/launchctl",
                "print-disabled",
                &format!("user/{uid}"),
            ]));
            commands.push(words(&[
                "/bin/launchctl",
                "print",
                &format!("user/{uid}/{label}"),
            ]));
        }
        commands
    } else {
        let unit = format!("{label}.service");
        vec![
            words(&["/usr/bin/systemctl", "--user", "disable", "--now", &unit]),
            words(&["/usr/bin/systemctl", "--user", "daemon-reload"]),
        ]
    }
}

/// Copy a state directory's files, as `cp -Rp` would for these tests.
fn copy_state(from: &Path, to: &Path) {
    fs::DirBuilder::new().mode(0o700).create(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
}

fn create_chat(store: &mut quip_store::Store, cwd: &Path) -> quip_types::Session {
    let quip_types::CommandResult::Session(chat) = store
        .execute(
            &quip_types::CommandRequest::new(quip_types::Command::CreateSession {
                id: quip_types::SessionId::new(),
                branch_id: quip_types::BranchId::new(),
                parent_id: None,
                cwd: cwd.to_str().unwrap().into(),
                name: "Agent".into(),
                environment: None,
                tools: None,
            }),
            1,
        )
        .unwrap()
        .result
    else {
        panic!("expected a session");
    };
    chat
}

/// Spawn a worktree agent of `parent` working in `directory`, and cancel it
/// when `finished`, as a cancelled agent keeps its worktree.
fn spawn_worktree(
    store: &mut quip_store::Store,
    state: &Path,
    parent: quip_types::SessionId,
    directory: &Path,
    finished: bool,
    now: quip_types::TimestampMs,
) -> quip_types::SessionId {
    let blobs = quip_store::BlobStore::open(state.join("blobs")).unwrap();
    let policy = quip_store::AgentPolicy::new("fixture-qwen".into());
    let id = quip_types::SessionId::new();
    let mut execute = |command, now| {
        store
            .execute_agent(
                &quip_types::AgentRequest {
                    id: quip_types::CommandId::new(),
                    command,
                },
                quip_store::AgentActor::User,
                &policy,
                &blobs,
                now,
            )
            .unwrap();
    };
    execute(
        quip_types::AgentCommand::Spawn(Box::new(quip_types::SpawnAgent {
            context: None,
            effort: None,
            reason: None,
            id,
            parent_id: parent,
            branch_id: quip_types::BranchId::new(),
            parent_goal: None,
            name: "Child".into(),
            objective: "Change the fixture in a worktree of its own.".into(),
            model: None,
            permissions: quip_types::AgentPermissions {
                files: quip_types::AgentFileAccess::ReadWrite,
                shell: true,
                browser: false,
                spawn: false,
            },
            workspace: quip_types::AgentWorkspace::Worktree {
                directory: directory.to_str().unwrap().into(),
                branch: format!("quip/{id}"),
                base_commit: "a".repeat(40),
            },
        })),
        now,
    );
    if finished {
        execute(
            quip_types::AgentCommand::Update {
                id,
                expected_revision: 1,
                state: quip_types::AgentState::Cancelled,
                reason: None,
                result: None,
            },
            now + 1,
        );
    }
    id
}

/// Hold the state lock as a daemon started on the directory would, across
/// a move of the directory.
fn hold_lock(state: &Path) -> File {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(state.join("daemon.lock"))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&file).unwrap();
    file
}

fn rebind(paths: &RuntimePaths, options: &RebindOptions) -> Result<RebindReport> {
    StateGuard::rebind(paths, options, |_| Ok(true))
}

fn refusal_text(result: Result<RebindReport>) -> String {
    match result {
        Err(RuntimeError::State(message)) => message,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn binding_json(state: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(state.join(BINDING_FILE)).unwrap()).unwrap()
}

#[test]
fn a_moved_state_directory_is_rebound_once_and_then_starts() {
    let installations = Installations::new();
    let old = installations.bound("old-state", "config");
    fs::rename(&old.state, installations.root.join("new-state")).unwrap();
    let paths = installations.paths("new-state", "config");

    let Err(RuntimeError::BindingMismatch(mismatch)) = StateGuard::acquire(&paths) else {
        panic!("a moved state directory must not start");
    };
    assert_eq!(
        mismatch.to_string(),
        format!(
            "state directory {new} was bound as {old} with config {config} (this command uses \
             {config}). If you moved it, stop Quip and run: quip --state-dir {new} --config-dir \
             {config} daemon rebind --offline",
            new = paths.state.display(),
            old = old.state.display(),
            config = paths.config.display(),
        )
    );

    let mut seen = None;
    let report = StateGuard::rebind(&paths, &installations.options(), |change| {
        seen = Some(change.clone());
        Ok(true)
    })
    .unwrap();
    let change = report.change.clone().unwrap();
    assert!(report.rebound);
    assert_eq!(seen.as_ref(), Some(&change));
    assert_eq!(
        change.previous,
        BoundPaths {
            state: old.state.clone(),
            config: old.config.clone(),
        }
    );
    assert_eq!(
        (&change.state, &change.config),
        (&paths.state, &paths.config)
    );
    assert!(change.state_changed);
    assert!(change.warnings.is_empty());

    let binding = binding_json(&paths.state);
    assert_eq!(binding["application"], "quip");
    assert_eq!(binding["version"], 1);
    assert_eq!(binding["state"], paths.state.to_str().unwrap());
    assert_eq!(binding["config"], paths.config.to_str().unwrap());
    assert_eq!(
        binding["rebound_from"],
        serde_json::json!({
            "state": old.state.to_str().unwrap(),
            "config": old.config.to_str().unwrap(),
        })
    );
    assert!(binding["rebound_at"].as_u64().unwrap() > 0);
    drop(StateGuard::acquire(&paths).unwrap());

    let again = rebind(&paths, &installations.options()).unwrap();
    assert_eq!(
        serde_json::to_value(&again).unwrap(),
        serde_json::json!({"rebound": false})
    );
    assert_eq!(binding_json(&paths.state), binding);
}

#[test]
fn another_config_keeps_its_settings_unless_an_empty_one_is_allowed() {
    let installations = Installations::new();
    let old = installations.bound("state", "config-a");
    fs::write(old.config.join("settings.toml"), "schema_version = 1\n").unwrap();
    let paths = installations.paths("state", "config-b");
    let before = fs::read(paths.state.join(BINDING_FILE)).unwrap();

    let Err(error @ RuntimeError::BindingMismatch(_)) = StateGuard::acquire(&paths) else {
        panic!("another config home must not start");
    };
    let config = fs::canonicalize(&paths.config).unwrap();
    assert_eq!(
        error.to_string(),
        format!(
            "state directory {state} is bound to config {old} (this command uses {config}). If \
             you moved it, stop Quip and run: quip --state-dir {state} --config-dir {config} \
             daemon rebind --offline",
            state = paths.state.display(),
            old = old.config.display(),
            config = config.display(),
        )
    );

    assert_eq!(
        refusal_text(rebind(&paths, &installations.options())),
        format!(
            "{new} has no settings.toml, but the previous config {old} does. Move or copy the \
             config directory first, or pass --allow-empty-config.",
            new = config.display(),
            old = old.config.display(),
        )
    );
    let declined = StateGuard::rebind(
        &paths,
        &RebindOptions {
            allow_empty_config: true,
            ..installations.options()
        },
        |_| Ok(false),
    );
    assert_eq!(
        refusal_text(declined),
        "rebind cancelled; the binding is unchanged"
    );
    assert_eq!(fs::read(paths.state.join(BINDING_FILE)).unwrap(), before);

    let report = rebind(
        &paths,
        &RebindOptions {
            allow_empty_config: true,
            ..installations.options()
        },
    )
    .unwrap();
    assert!(!report.change.unwrap().state_changed);
    assert!(!config.join("settings.toml").exists());
    drop(StateGuard::acquire(&paths).unwrap());
}

#[test]
fn a_running_daemon_a_newer_binding_or_no_binding_is_refused() {
    let installations = Installations::new();
    let paths = installations.bound("state", "config");
    let other = installations.paths("state", "other-config");
    let guard = StateGuard::acquire(&paths).unwrap();
    assert_eq!(
        refusal_text(rebind(&other, &installations.options())),
        format!(
            "another Quip process owns this state directory, such as a daemon started with `quip \
             daemon run` for ({}, {}). Stop it (Ctrl-C in its terminal), then rerun this command.",
            paths.state.display(),
            paths.config.display(),
        )
    );
    assert!(!other.config.exists());
    // A service of these directories stops with Quip's own command.
    let registration = installations.registration(&paths.state);
    install_registration(&registration);
    assert_eq!(
        refusal_text(rebind(&other, &installations.options())),
        format!(
            "the user service of ({state}, {config}) owns this state directory. Stop it with this \
             command, then rerun this one:\n  quip --state-dir {state} --config-dir {config} stop",
            state = paths.state.display(),
            config = paths.config.display(),
        )
    );
    fs::remove_file(&registration).unwrap();
    drop(guard);

    let mut binding = binding_json(&paths.state);
    binding["version"] = 2.into();
    fs::write(
        paths.state.join(BINDING_FILE),
        serde_json::to_vec(&binding).unwrap(),
    )
    .unwrap();
    assert_eq!(
        refusal_text(rebind(&other, &installations.options())),
        NEWER_BINDING
    );
    assert!(
        matches!(StateGuard::acquire(&paths), Err(RuntimeError::State(message)) if message == NEWER_BINDING)
    );

    let fresh = installations.paths("fresh-state", "config");
    assert_eq!(
        refusal_text(rebind(&fresh, &installations.options())),
        "this state directory has no binding yet; start the daemon normally"
    );
    assert!(!fresh.state.exists());
}

#[test]
fn the_previous_binding_service_registration_must_be_removed_first() {
    let installations = Installations::new();
    let old = installations.bound("old-state", "config");
    fs::rename(&old.state, installations.root.join("new-state")).unwrap();
    let paths = installations.paths("new-state", "config");
    let registration = installations.registration(&old.state);
    fs::create_dir_all(registration.parent().unwrap()).unwrap();
    fs::write(&registration, "fixture registration").unwrap();

    let uid = rustix::process::geteuid().as_raw();
    let id = registration
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(id.starts_with("io.quip.daemon."), "{id}");
    let commands = if cfg!(target_os = "macos") {
        format!(
            "  launchctl bootout gui/{uid}/{id}\n  rm {}",
            registration.display()
        )
    } else {
        format!(
            "  systemctl --user disable --now {id}.service\n  rm {}\n  systemctl --user daemon-reload",
            registration.display()
        )
    };
    let installed = format!(
        "the user service for the previous binding ({}, {}) is still installed at {}. Rerun this \
         command with --remove-stale-service, or remove it with these commands and rerun this \
         command:\n{commands}",
        old.state.display(),
        old.config.display(),
        registration.display(),
    );
    assert_eq!(
        refusal_text(rebind(&paths, &installations.options())),
        installed
    );

    // Every service step is named at once, the registration first.
    install_manifest(
        &old.config,
        &BoundPaths {
            state: old.state.clone(),
            config: old.config.clone(),
        },
    );
    assert_eq!(
        refusal_text(rebind(&paths, &installations.options())),
        format!(
            "rebind refused:\n- {installed}\n- {} belongs to the previous binding ({}, {}). Rerun \
             this command with --remove-stale-service to set it aside, or rename it aside \
             yourself; then run `quip daemon install` after rebinding.",
            old.config.join("service").display(),
            old.state.display(),
            old.config.display(),
        )
    );

    fs::remove_file(&registration).unwrap();
    fs::rename(old.config.join("service"), old.config.join("service.old")).unwrap();
    assert!(rebind(&paths, &installations.options()).unwrap().rebound);
}

#[test]
fn a_busy_moved_directory_names_the_command_that_stops_its_daemon() {
    let installations = Installations::new();
    let old = installations.bound("old-state", "config");
    fs::rename(&old.state, installations.root.join("new-state")).unwrap();
    let paths = installations.paths("new-state", "config");
    // The daemon started on the old path keeps its lock across the move.
    let held = hold_lock(&paths.state);

    assert_eq!(
        refusal_text(rebind(&paths, &installations.options())),
        format!(
            "another Quip process owns this state directory, such as a daemon started with `quip \
             daemon run` for ({}, {}). Stop it (Ctrl-C in its terminal), then rerun this command.",
            old.state.display(),
            old.config.display(),
        )
    );

    // `quip stop` cannot reach a service whose state directory moved.
    let registration = installations.registration(&old.state);
    install_registration(&registration);
    let id = registration.file_stem().unwrap().to_str().unwrap();
    let uid = rustix::process::geteuid().as_raw();
    let stop = if cfg!(target_os = "macos") {
        format!("launchctl bootout gui/{uid}/{id}")
    } else {
        format!("systemctl --user stop {id}.service")
    };
    assert_eq!(
        refusal_text(rebind(&paths, &installations.options())),
        format!(
            "the user service installed for the previous binding ({}, {}) still owns this state \
             directory, and Quip's service commands cannot reach it. Stop it with this command, \
             then rerun this one:\n  {stop}",
            old.state.display(),
            old.config.display(),
        )
    );

    // Once stopped, the rebind goes on to the registration itself.
    drop(held);
    assert!(
        refusal_text(rebind(&paths, &installations.options()))
            .starts_with("the user service for the previous binding")
    );
}

#[test]
fn refusals_without_a_way_forward_come_before_any_service_step() {
    let installations = Installations::new();
    let old = installations.bound("old-state", "config");
    fs::write(old.config.join("settings.toml"), "schema_version = 1\n").unwrap();
    let mut store = quip_store::Store::open(old.database()).unwrap();
    let finished = create_chat(
        &mut store,
        &old.state.join("agent-workspaces/worktrees/finished"),
    );
    drop(store);
    install_registration(&installations.registration(&old.state));
    install_manifest(
        &old.config,
        &BoundPaths {
            state: old.state.clone(),
            config: old.config.clone(),
        },
    );
    fs::rename(&old.state, installations.root.join("new-state")).unwrap();

    let paths = installations.paths("new-state", "config");
    let stranded = format!(
        "1 finished or deleted chat has working directories under the previous state directory \
         {}: {}. Rebinding would leave them pointing there; rerun this command with \
         --rewrite-worktrees to move them to {}, or move the state directory back.",
        old.state.display(),
        finished.id,
        paths.state.display(),
    );
    assert_eq!(
        refusal_text(rebind(&paths, &installations.options())),
        stranded
    );
    // Every refusal that leaves the service alone is named at once.
    let other = installations.paths("new-state", "other-config");
    assert_eq!(
        refusal_text(rebind(&other, &installations.options())),
        format!(
            "rebind refused:\n- {} has no settings.toml, but the previous config {} does. Move \
             or copy the config directory first, or pass --allow-empty-config.\n- {stranded}",
            other.config.display(),
            old.config.display(),
        )
    );
}

#[test]
fn a_service_directory_installed_for_another_binding_is_refused() {
    let installations = Installations::new();
    let old = installations.bound("state", "config-a");
    let target = installations.paths("state", "config-b");
    let service = target.config.join("service");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&service)
        .unwrap();
    let manifest = |config: &Path| {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(service.join("owner.json"))
            .unwrap();
        file.write_all(
            &serde_json::to_vec(&serde_json::json!({
                "application": "quip",
                "version": 1,
                "identity": {"state": old.state, "config": config},
            }))
            .unwrap(),
        )
        .unwrap();
    };
    // A binding no longer in use, but not the previous one, is set aside
    // only by hand.
    let third = installations.root.join("config-c");
    manifest(&third);
    let config = fs::canonicalize(&target.config).unwrap();
    let foreign = format!(
        "{} belongs to the binding ({}, {}). Rename it aside, then run `quip daemon install` after \
         rebinding.",
        config.join("service").display(),
        old.state.display(),
        third.display(),
    );
    assert_eq!(
        refusal_text(rebind(&target, &installations.options())),
        foreign
    );
    let remove = RebindOptions {
        remove_stale_service: true,
        ..installations.options()
    };
    assert_eq!(
        refusal_text(rebind(&target, &remove)),
        format!(
            "{foreign} --remove-stale-service sets aside only the previous binding's service \
             directory."
        )
    );
    assert!(service.join("owner.json").is_file());

    manifest(&old.config);
    assert_eq!(
        refusal_text(rebind(&target, &installations.options())),
        format!(
            "{} belongs to the previous binding ({}, {}). Rerun this command with \
             --remove-stale-service to set it aside, or rename it aside yourself; then run `quip \
             daemon install` after rebinding.",
            config.join("service").display(),
            old.state.display(),
            old.config.display(),
        )
    );

    // A manifest for the binding being written is this installation's own.
    manifest(&config);
    assert!(rebind(&target, &installations.options()).unwrap().rebound);
}

#[test]
fn chats_working_under_the_previous_state_directory_are_not_stranded() {
    let installations = Installations::new();
    let old = installations.bound("old-state", "config");
    let mut store = quip_store::Store::open(old.database()).unwrap();
    let mut chat = |cwd: PathBuf| {
        let quip_types::CommandResult::Session(chat) = store
            .execute(
                &quip_types::CommandRequest::new(quip_types::Command::CreateSession {
                    id: quip_types::SessionId::new(),
                    branch_id: quip_types::BranchId::new(),
                    parent_id: None,
                    cwd: cwd.to_str().unwrap().into(),
                    name: "Agent".into(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap()
            .result
        else {
            panic!("expected a session");
        };
        chat
    };
    let running = chat(old.state.join("worktrees/running"));
    let finished = chat(old.state.join("worktrees/finished"));
    chat(installations.root.join("project"));
    let quip_types::CommandResult::Run(run) = store
        .execute(
            &quip_types::CommandRequest::new(quip_types::Command::BeginRun {
                id: quip_types::RunId::new(),
                session_id: running.id,
                branch_id: running.active_branch,
            }),
            2,
        )
        .unwrap()
        .result
    else {
        panic!("expected a run");
    };
    drop(store);
    fs::rename(&old.state, installations.root.join("new-state")).unwrap();
    let paths = installations.paths("new-state", "config");
    let before = fs::read(paths.state.join(BINDING_FILE)).unwrap();

    assert_eq!(
        refusal_text(rebind(&paths, &installations.options())),
        format!(
            "1 chat is still running in directories under the previous state directory {}: {}. \
             Finish or cancel these agents from the old location first.",
            old.state.display(),
            running.id,
        )
    );

    let mut store = quip_store::Store::open(paths.database()).unwrap();
    store
        .execute(
            &quip_types::CommandRequest::new(quip_types::Command::SetRunState {
                lease: run.lease(),
                state: quip_types::RunState::Completed,
                reason: None,
            }),
            3,
        )
        .unwrap();
    drop(store);
    let mut ids = [running.id, finished.id];
    ids.sort_by_key(|id| id.to_string());
    assert_eq!(
        refusal_text(rebind(&paths, &installations.options())),
        format!(
            "2 finished or deleted chats have working directories under the previous state \
             directory {}: {}, {}. Rebinding would leave them pointing there; rerun this command \
             with --rewrite-worktrees to move them to {}, or move the state directory back.",
            old.state.display(),
            ids[0],
            ids[1],
            paths.state.display(),
        )
    );
    assert_eq!(fs::read(paths.state.join(BINDING_FILE)).unwrap(), before);
}

#[test]
fn a_copied_state_directory_becomes_separate_only_when_asked() {
    let installations = Installations::new();
    let old = installations.bound("old-state", "config");
    let copy = installations.root.join("copy-state");
    fs::DirBuilder::new().mode(0o700).create(&copy).unwrap();
    for name in [BINDING_FILE, "daemon.lock"] {
        fs::copy(old.state.join(name), copy.join(name)).unwrap();
    }
    // The original keeps its service; a copy does not strand it.
    let registration = installations.registration(&old.state);
    fs::create_dir_all(registration.parent().unwrap()).unwrap();
    fs::write(&registration, "fixture registration").unwrap();
    let paths = installations.paths("copy-state", "config");
    let original = fs::read(old.state.join(BINDING_FILE)).unwrap();

    assert_eq!(
        refusal_text(rebind(&paths, &installations.options())),
        format!(
            "the previous state directory {old} still exists and is bound to itself, so {new} is \
             a copy of it. Pass --independent-copy to make the copy a separate installation; it \
             then shares the repositories' agent worktree registrations and branch names with \
             {old}.",
            old = old.state.display(),
            new = paths.state.display(),
        )
    );
    let report = rebind(
        &paths,
        &RebindOptions {
            independent_copy: true,
            ..installations.options()
        },
    )
    .unwrap();
    assert_eq!(
        report.change.unwrap().warnings,
        [
            format!(
                "{} and {} are separate installations that share the repositories' agent \
                 worktree registrations and branch names.",
                paths.state.display(),
                old.state.display(),
            ),
            format!(
                "{} and {} share the config directory {}, so only one of them can install the \
                 user service there.",
                paths.state.display(),
                old.state.display(),
                old.config.display(),
            )
        ]
    );
    assert_eq!(fs::read(old.state.join(BINDING_FILE)).unwrap(), original);
    drop(StateGuard::acquire(&old).unwrap());
    drop(StateGuard::acquire(&paths).unwrap());
}

#[test]
fn a_copy_needs_its_own_config_while_the_original_service_runs_from_the_shared_one() {
    let installations = Installations::new();
    let old = installations.bound("old-state", "config");
    fs::write(old.config.join("settings.toml"), "schema_version = 1\n").unwrap();
    let original = BoundPaths {
        state: old.state.clone(),
        config: old.config.clone(),
    };
    install_manifest(&old.config, &original);
    install_registration(&installations.registration(&old.state));
    copy_state(&old.state, &installations.root.join("copy-state"));
    let independent = RebindOptions {
        independent_copy: true,
        ..installations.options()
    };

    let paths = installations.paths("copy-state", "config");
    let settings = old.config.join("settings.toml");
    assert_eq!(
        refusal_text(rebind(&paths, &independent)),
        format!(
            "{} holds the user service of ({}, {}), which still runs from it, so {} needs a \
             config directory of its own. Create one and rebind to it:\n  mkdir -m 700 \
             NEW_CONFIG\n  cp {} NEW_CONFIG/\n  quip --state-dir {} --config-dir NEW_CONFIG \
             daemon rebind --offline --independent-copy",
            old.config.join("service").display(),
            old.state.display(),
            old.config.display(),
            paths.state.display(),
            settings.display(),
            paths.state.display(),
        )
    );
    assert!(old.config.join("service/owner.json").is_file());

    // Following the printed commands leaves the original's service in place.
    let own = installations.root.join("copy-config");
    fs::DirBuilder::new().mode(0o700).create(&own).unwrap();
    fs::copy(&settings, own.join("settings.toml")).unwrap();
    let paths = installations.paths("copy-state", "copy-config");
    let change = rebind(&paths, &independent).unwrap().change.unwrap();
    assert_eq!(change.warnings.len(), 1, "{:?}", change.warnings);
    assert!(old.config.join("service/owner.json").is_file());
    drop(StateGuard::acquire(&old).unwrap());
    drop(StateGuard::acquire(&paths).unwrap());
}

#[test]
fn a_copy_with_chats_in_the_original_worktrees_stays_a_copy() {
    let installations = Installations::new();
    let old = installations.bound("old-state", "config");
    let mut store = quip_store::Store::open(old.database()).unwrap();
    let child = create_chat(
        &mut store,
        &old.state.join("agent-workspaces/worktrees/child"),
    );
    drop(store);
    copy_state(&old.state, &installations.root.join("copy-state"));
    let paths = installations.paths("copy-state", "config");
    let before = fs::read(paths.state.join(BINDING_FILE)).unwrap();

    // Moving the chats would take the original's worktrees from it.
    assert_eq!(
        refusal_text(rebind(
            &paths,
            &RebindOptions {
                independent_copy: true,
                rewrite_worktrees: true,
                ..installations.options()
            }
        )),
        format!(
            "1 chat in the copy works in directories under {old}: {}. As a separate installation \
             the copy would keep working in the agent worktrees of {old}, and \
             --rewrite-worktrees moves only the worktrees of a moved state directory, because Git \
             registers each worktree at one place; keep using {old} instead of the copy.",
            child.id,
            old = old.state.display(),
        )
    );
    assert_eq!(fs::read(paths.state.join(BINDING_FILE)).unwrap(), before);
}

#[test]
fn a_refused_or_declined_rebind_creates_no_config_directory() {
    let installations = Installations::new();
    let old = installations.bound("state", "config-a");
    fs::write(old.config.join("settings.toml"), "schema_version = 1\n").unwrap();
    let typo = installations.root.join("typo");
    let paths = installations.paths("state", "typo/deep/config-b");

    assert_eq!(
        refusal_text(rebind(&paths, &installations.options())),
        format!(
            "{} has no settings.toml, but the previous config {} does. Move or copy the config \
             directory first, or pass --allow-empty-config.",
            paths.config.display(),
            old.config.display(),
        )
    );
    assert!(!typo.exists());
    let allowed = RebindOptions {
        allow_empty_config: true,
        ..installations.options()
    };
    let declined = StateGuard::rebind(&paths, &allowed, |change| {
        assert_eq!(change.config, paths.config);
        Ok(false)
    });
    assert_eq!(
        refusal_text(declined),
        "rebind cancelled; the binding is unchanged"
    );
    assert!(!typo.exists());

    // A confirmed rebind creates the directory it records.
    assert!(rebind(&paths, &allowed).unwrap().rebound);
    let metadata = fs::metadata(&paths.config).unwrap();
    assert!(metadata.is_dir());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
    assert_eq!(
        binding_json(&paths.state)["config"],
        paths.config.to_str().unwrap()
    );
    drop(StateGuard::acquire(&paths).unwrap());

    // `..` below a missing directory cannot be resolved without creating it.
    let parent = installations.paths("state", "missing/../elsewhere");
    assert_eq!(
        refusal_text(rebind(&parent, &allowed)),
        format!(
            "{} does not exist; name it without `..`",
            parent.config.display()
        )
    );
    assert!(!installations.root.join("missing").exists());
}

#[test]
fn a_special_file_at_the_previous_binding_is_never_opened() {
    let installations = Installations::new();
    let old = installations.bound("old-state", "config");
    fs::rename(&old.state, installations.root.join("new-state")).unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&old.state)
        .unwrap();
    let fifo = old.state.join(BINDING_FILE);
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(made.success());
    let paths = installations.paths("new-state", "config");
    let options = installations.options();

    // Reading a FIFO would wait for a writer forever.
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || sender.send(rebind(&paths, &options)).unwrap());
    let report = receiver
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("rebind must not wait on a FIFO")
        .unwrap();
    // Not a copy: the previous directory holds no binding file.
    assert!(report.change.unwrap().warnings.is_empty());
}

#[test]
fn an_interrupted_rebind_keeps_the_old_binding_and_the_next_one_cleans_up() {
    let installations = Installations::new();
    let old = installations.bound("state", "config-a");
    let target = installations.paths("state", "config-b");
    let before = fs::read(old.state.join(BINDING_FILE)).unwrap();
    let leftover = old
        .state
        .join(format!("binding.{}.tmp", quip_types::CommandId::new()));
    let unrelated = old.state.join("binding.not-a-command-id.tmp");
    fs::write(&unrelated, "kept").unwrap();

    // A crash before the rename leaves the complete temporary behind.
    let result = rebind_with(
        &target,
        &installations.options(),
        &FakeManager::default(),
        |_| Ok(true),
        |temporary| {
            fs::copy(temporary, &leftover)?;
            Err(io::Error::other("injected crash before rename"))
        },
    );
    assert!(result.is_err());
    assert_eq!(fs::read(old.state.join(BINDING_FILE)).unwrap(), before);
    assert!(leftover.is_file());
    drop(StateGuard::acquire(&old).unwrap());

    assert!(rebind(&target, &installations.options()).unwrap().rebound);
    assert!(!leftover.exists());
    assert!(unrelated.is_file());
    let temporaries = fs::read_dir(&old.state)
        .unwrap()
        .filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            binding_temporary(&name)
        })
        .count();
    assert_eq!(temporaries, 0);
    drop(StateGuard::acquire(&target).unwrap());
}

#[test]
fn refusals_list_five_chats_and_count_the_rest() {
    let ids: Vec<_> = (0..7).map(|_| quip_types::SessionId::new()).collect();
    let text = listed(ids.iter().copied());
    assert_eq!(
        text,
        format!(
            "{}, {}, {}, {}, {} and 2 more",
            ids[0], ids[1], ids[2], ids[3], ids[4]
        )
    );
    assert_eq!(listed(ids[..1].iter().copied()), ids[0].to_string());
}

#[test]
fn the_previous_binding_service_is_removed_and_set_aside_once_confirmed() {
    let installations = Installations::new();
    let old = installations.bound("old-state", "config");
    install_manifest(
        &old.config,
        &BoundPaths {
            state: old.state.clone(),
            config: old.config.clone(),
        },
    );
    let registration = installations.registration(&old.state);
    let label = service_label(&registration);
    install_rendered_registration(
        &registration,
        &label,
        &old.config.join("service/bin/0123456789abcdef/quip"),
    );
    fs::rename(&old.state, installations.root.join("new-state")).unwrap();
    let paths = installations.paths("new-state", "config");
    let options = RebindOptions {
        remove_stale_service: true,
        ..installations.options()
    };
    let manager = FakeManager {
        loaded: true,
        ..FakeManager::default()
    };

    // The confirmation shows what would be removed; declining removes nothing.
    let declined = rebind_with(
        &paths,
        &options,
        &manager,
        |change| {
            assert_eq!(change.removed_service.as_ref(), Some(&registration));
            let aside = change.service_set_aside.as_ref().unwrap();
            assert_eq!(aside.parent(), Some(old.config.as_path()));
            assert!(
                aside
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("service.rebound-")
            );
            assert!(change.next_steps.is_empty());
            Ok(false)
        },
        |_| Ok(()),
    );
    assert_eq!(
        refusal_text(declined),
        "rebind cancelled; the binding is unchanged"
    );
    assert!(manager.commands().is_empty());
    assert!(registration.is_file());
    assert!(old.config.join("service/owner.json").is_file());

    let report = rebind_with(&paths, &options, &manager, |_| Ok(true), |_| Ok(())).unwrap();
    assert!(report.rebound);
    assert_eq!(manager.commands(), removal_commands(&label, true));
    assert!(!registration.exists());
    assert!(!old.config.join("service").exists());
    let change = report.change.unwrap();
    assert_eq!(change.removed_service, Some(registration));
    let aside = change.service_set_aside.unwrap();
    assert!(aside.join("owner.json").is_file());
    let quip = format!(
        "quip --state-dir {} --config-dir {}",
        shell_word(&paths.state),
        shell_word(&paths.config)
    );
    assert_eq!(
        change.next_steps,
        [format!("{quip} daemon install"), format!("{quip} start")]
    );
    assert_eq!(
        binding_json(&paths.state)["state"],
        paths.state.to_str().unwrap()
    );
    drop(StateGuard::acquire(&paths).unwrap());
}

#[test]
fn only_a_registration_quip_installed_for_the_previous_binding_is_removed() {
    let installations = Installations::new();
    let old = installations.bound("state", "config-a");
    let registration = installations.registration(&old.state);
    let label = service_label(&registration);
    let target = installations.paths("state", "config-b");
    let options = RebindOptions {
        remove_stale_service: true,
        ..installations.options()
    };
    let uid = rustix::process::geteuid().as_raw();
    let commands = if cfg!(target_os = "macos") {
        format!(
            "  launchctl bootout gui/{uid}/{label}\n  rm {}",
            registration.display()
        )
    } else {
        format!(
            "  systemctl --user disable --now {label}.service\n  rm {}\n  systemctl --user \
             daemon-reload",
            registration.display()
        )
    };
    let config = fs::canonicalize(&target.config).unwrap_or(target.config.clone());
    let refusal = |reason: String| {
        format!(
            "the user service for the previous binding ({}, {}) is installed at {}, but \
             --remove-stale-service removes only a registration Quip installed for that binding, \
             and {reason}. Remove it with these commands, then rerun this command:\n{commands}",
            old.state.display(),
            old.config.display(),
            registration.display(),
        )
    };
    let manager = FakeManager::default();

    let program = old.config.join("service/bin/0123456789abcdef/quip");
    install_rendered_registration(&registration, "io.quip.daemon.other", &program);
    assert_eq!(
        refusal_text(rebind_with(
            &target,
            &options,
            &manager,
            |_| Ok(true),
            |_| Ok(())
        )),
        refusal(format!(
            "its label is \"io.quip.daemon.other\", not {label}"
        ))
    );
    let elsewhere = Path::new("/usr/local/bin/quip");
    install_rendered_registration(&registration, &label, elsewhere);
    assert_eq!(
        refusal_text(rebind_with(
            &target,
            &options,
            &manager,
            |_| Ok(true),
            |_| Ok(())
        )),
        refusal(format!(
            "its program \"/usr/local/bin/quip\" is not in {} or {}",
            old.config.join("service/bin").display(),
            config.join("service/bin").display(),
        ))
    );
    // Quip never renders `..`, but a registration edited by hand can hold it.
    install_rendered_registration(
        &registration,
        &label,
        &old.config.join("service/bin/up/quip"),
    );
    let edited = fs::read_to_string(&registration)
        .unwrap()
        .replace("/service/bin/up/", "/service/bin/../../elsewhere/");
    fs::write(&registration, edited).unwrap();
    let escaping = old.config.join("service/bin/../../elsewhere/quip");
    assert!(
        refusal_text(rebind_with(
            &target,
            &options,
            &manager,
            |_| Ok(true),
            |_| Ok(())
        ))
        .contains(&format!("its program {escaping:?} is not in"))
    );
    fs::remove_file(&registration).unwrap();
    install_registration(&registration);
    fs::set_permissions(&registration, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        refusal_text(rebind_with(
            &target,
            &options,
            &manager,
            |_| Ok(true),
            |_| Ok(())
        )),
        refusal(
            "it cannot be read: service ownership check failed: the registration is not in the \
             form Quip writes"
                .into()
        )
    );
    fs::set_permissions(&registration, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        refusal_text(rebind_with(&target, &options, &manager, |_| Ok(true), |_| Ok(())))
            .contains("it cannot be read: service ownership check failed: service file is not a private regular file owned by this user")
    );
    assert!(manager.commands().is_empty());
    assert!(registration.is_file());

    // A config change leaves the registration's program in the previous
    // config; a job launchd has not loaded is only deleted.
    fs::remove_file(&registration).unwrap();
    install_rendered_registration(&registration, &label, &program);
    let report = rebind_with(&target, &options, &manager, |_| Ok(true), |_| Ok(())).unwrap();
    assert_eq!(manager.commands(), removal_commands(&label, false));
    assert!(!registration.exists());
    let change = report.change.unwrap();
    assert_eq!(change.removed_service, Some(registration));
    assert_eq!(change.service_set_aside, None);
    assert_eq!(change.next_steps.len(), 2, "{:?}", change.next_steps);
    drop(StateGuard::acquire(&target).unwrap());
}

#[test]
fn stale_background_job_can_be_unloaded_while_launchd_retries_only_if_it_matches() {
    let installations = Installations::new();
    let platform = ServicePlatform::Launchd;
    let uid = rustix::process::geteuid().as_raw();
    let id = "io.quip.daemon.fixture";
    let file = service::unit_directory(platform, &installations.home)
        .join(service::registration_name(platform, id));
    let previous = BoundPaths {
        state: installations.root.join("state"),
        config: installations.root.join("config"),
    };
    let program = previous.config.join("service/bin/0123456789abcdef/quip");
    let desktop = service::registration_fixture(platform, id, &program);
    let place = "  <key>RunAtLoad</key>";
    let background = desktop.replace(place, &format!("{}{place}", service::BACKGROUND));
    let registration = Registration {
        platform,
        uid,
        id: id.into(),
        home: installations.home.clone(),
        file: file.clone(),
    };
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, desktop).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        registration.stop_command(),
        format!("launchctl bootout gui/{uid}/{id}")
    );
    fs::write(&file, &background).unwrap();
    let target = format!("user/{uid}/{id}");
    assert_eq!(
        registration.stop_command(),
        format!("launchctl bootout {target}")
    );
    assert_eq!(
        registration.removal_commands(),
        format!("  launchctl bootout {target}\n  rm {}", shell_word(&file))
    );
    let contents = registration
        .verify([&previous.config, &previous.config])
        .unwrap();
    for (path, executable) in [
        (file.with_extension("other"), program.clone()),
        (file.clone(), program.with_file_name("other")),
    ] {
        let manager = FakeManager {
            scheduled: Some((path, executable)),
            ..FakeManager::default()
        };
        let error = registration
            .remove(&manager, &contents, &previous)
            .unwrap_err();
        assert!(error.to_string().contains("different registration"));
        assert!(!error.to_string().contains("bootout"));
        assert!(!manager.commands().iter().any(|words| words[1] == "bootout"));
        assert_eq!(fs::read(&file).unwrap(), contents);
    }
    let manager = FakeManager {
        scheduled: Some((file.clone(), program)),
        ..FakeManager::default()
    };
    registration.remove(&manager, &contents, &previous).unwrap();
    assert_eq!(
        manager.commands().last().unwrap().as_slice(),
        ["/bin/launchctl", "bootout", &target]
    );
    assert!(!file.exists());
}

#[test]
fn a_failed_unload_keeps_the_binding_and_names_the_commands() {
    let installations = Installations::new();
    let old = installations.bound("old-state", "config");
    install_manifest(
        &old.config,
        &BoundPaths {
            state: old.state.clone(),
            config: old.config.clone(),
        },
    );
    let registration = installations.registration(&old.state);
    let label = service_label(&registration);
    install_rendered_registration(
        &registration,
        &label,
        &old.config.join("service/bin/0123456789abcdef/quip"),
    );
    fs::rename(&old.state, installations.root.join("new-state")).unwrap();
    let paths = installations.paths("new-state", "config");
    let before = fs::read(paths.state.join(BINDING_FILE)).unwrap();
    let manager = FakeManager {
        loaded: true,
        failing: Some(if cfg!(target_os = "macos") {
            "bootout"
        } else {
            "disable"
        }),
        ..FakeManager::default()
    };
    let uid = rustix::process::geteuid().as_raw();
    let (operation, commands) = if cfg!(target_os = "macos") {
        (
            "bootout",
            format!(
                "  launchctl bootout gui/{uid}/{label}\n  rm {}",
                registration.display()
            ),
        )
    } else {
        (
            "disable",
            format!(
                "  systemctl --user disable --now {label}.service\n  rm {}\n  systemctl --user \
                 daemon-reload",
                registration.display()
            ),
        )
    };

    let result = rebind_with(
        &paths,
        &RebindOptions {
            remove_stale_service: true,
            ..installations.options()
        },
        &manager,
        |_| Ok(true),
        |_| Ok(()),
    );
    assert_eq!(
        refusal_text(result),
        format!(
            "the user service for the previous binding ({}, {}) could not be removed: service \
             manager {operation} failed with exit status Some(5). The binding is unchanged. \
             Remove the service with these commands, then rerun this command:\n{commands}",
            old.state.display(),
            old.config.display(),
        )
    );
    assert!(registration.is_file());
    assert!(old.config.join("service/owner.json").is_file());
    assert_eq!(fs::read(paths.state.join(BINDING_FILE)).unwrap(), before);
}

#[test]
fn finished_chats_move_with_a_moved_state_directory_when_asked() {
    let installations = Installations::new();
    let old = installations.bound("old-state", "config");
    let mut store = quip_store::Store::open(old.database()).unwrap();
    let project = installations.root.join("project");
    let root = create_chat(&mut store, &project);
    let worktrees = old.state.join("agent-workspaces/worktrees");
    // One worktree is still on disk; the other was cleaned up.
    let kept = spawn_worktree(
        &mut store,
        &old.state,
        root.id,
        &worktrees.join("kept"),
        true,
        2,
    );
    let cleaned = spawn_worktree(
        &mut store,
        &old.state,
        root.id,
        &worktrees.join("cleaned"),
        true,
        4,
    );
    fs::create_dir_all(worktrees.join("kept")).unwrap();
    let deleted = create_chat(&mut store, &old.state.join("scratch"));
    store
        .execute(
            &quip_types::CommandRequest::new(quip_types::Command::ArchiveSession {
                session_id: deleted.id,
                expected_revision: deleted.metadata_revision,
            }),
            6,
        )
        .unwrap();
    drop(store);
    fs::rename(&old.state, installations.root.join("new-state")).unwrap();
    let paths = installations.paths("new-state", "config");
    let journal_backups = || {
        fs::read_dir(&paths.state)
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("journal.sqlite3.pre-v")
            })
            .count()
    };
    let earlier = journal_backups();

    let mut planned = None;
    let report = StateGuard::rebind(
        &paths,
        &RebindOptions {
            rewrite_worktrees: true,
            ..installations.options()
        },
        |change| {
            planned = Some(change.rewritten_sessions);
            Ok(true)
        },
    )
    .unwrap();
    assert_eq!(planned, Some(3));
    let change = report.change.unwrap();
    assert_eq!(change.rewritten_sessions, 3);
    let moved = paths.state.join("agent-workspaces/worktrees");
    assert_eq!(
        change.next_steps,
        [format!(
            "git -C {} worktree repair {}",
            shell_word(&project),
            shell_word(&moved.join("kept"))
        )]
    );
    assert_eq!(journal_backups(), earlier + 1);

    let store = quip_store::Store::open(paths.database()).unwrap();
    for (id, directory) in [(kept, "kept"), (cleaned, "cleaned")] {
        let directory = moved.join(directory).to_str().unwrap().to_owned();
        assert_eq!(store.get_session(id).unwrap().cwd, directory);
        let quip_types::AgentWorkspace::Worktree {
            directory: agent, ..
        } = store.get_agent(id).unwrap().workspace
        else {
            panic!("expected a worktree agent");
        };
        assert_eq!(agent, directory);
    }
    assert_eq!(
        store.get_session(deleted.id).unwrap().cwd,
        paths.state.join("scratch").to_str().unwrap()
    );
    assert_eq!(
        store.get_session(root.id).unwrap().cwd,
        project.to_str().unwrap()
    );
    assert!(
        quip_store::sessions_under(&paths.database(), &old.state)
            .unwrap()
            .is_empty()
    );
    drop(store);
    drop(StateGuard::acquire(&paths).unwrap());
}

/// Run `git` in `directory` without the user's or the system's Git config.
fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn the_listed_repairs_find_moved_worktrees_linked_by_absolute_or_relative_paths() {
    let installations = Installations::new();
    let old = installations.bound("old-state", "config");
    let project = installations.root.join("project dir");
    fs::create_dir(&project).unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    git(
        &project,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "initial state",
        ],
    );
    let mut store = quip_store::Store::open(old.database()).unwrap();
    let root = create_chat(&mut store, &project);
    let worktrees = old.state.join("agent-workspaces/worktrees");
    fs::create_dir_all(&worktrees).unwrap();
    // Git 2.48 and later write relative links when asked; older ones ignore
    // the setting and write absolute ones.
    for (name, relative) in [("absolute", "false"), ("relative", "true")] {
        let directory = worktrees.join(name);
        git(
            &project,
            &[
                "-c",
                &format!("worktree.useRelativePaths={relative}"),
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("quip/{name}"),
                directory.to_str().unwrap(),
            ],
        );
        spawn_worktree(&mut store, &old.state, root.id, &directory, true, 2);
    }
    drop(store);
    fs::create_dir(installations.root.join("moved")).unwrap();
    fs::rename(&old.state, installations.root.join("moved/new-state")).unwrap();
    let paths = installations.paths("moved/new-state", "config");

    let report = rebind(
        &paths,
        &RebindOptions {
            rewrite_worktrees: true,
            ..installations.options()
        },
    )
    .unwrap();
    let steps = report.change.unwrap().next_steps;
    assert_eq!(steps.len(), 2, "{steps:?}");
    for step in &steps {
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(step)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{step}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let listed = git(&project, &["worktree", "list", "--porcelain"]);
    for name in ["absolute", "relative"] {
        let directory = paths.state.join("agent-workspaces/worktrees").join(name);
        assert!(
            listed.contains(&format!("worktree {}\n", directory.display())),
            "{listed}"
        );
        assert_eq!(
            git(&directory, &["branch", "--show-current"]).trim(),
            format!("quip/{name}")
        );
    }
    assert!(!listed.contains("prunable"), "{listed}");
}

#[test]
fn an_agent_whose_worktree_alone_is_under_the_previous_state_directory_moves_with_it() {
    let installations = Installations::new();
    let old = installations.bound("old-state", "config");
    let mut store = quip_store::Store::open(old.database()).unwrap();
    let root = create_chat(&mut store, &installations.root.join("project"));
    let worktree = old.state.join("agent-workspaces/worktrees/child");
    let agent = spawn_worktree(&mut store, &old.state, root.id, &worktree, false, 2);
    // Its chat was refreshed into another directory, but its worktree
    // assignment stays under the state directory.
    let elsewhere = installations.root.join("elsewhere");
    store
        .execute(
            &quip_types::CommandRequest::new(quip_types::Command::RefreshSessionEnvironment {
                session_id: agent,
                expected_revision: store.get_session(agent).unwrap().metadata_revision,
                environment: quip_types::EnvironmentId::new(),
                cwd: Some(elsewhere.to_str().unwrap().into()),
                descendants: false,
            }),
            3,
        )
        .unwrap();
    drop(store);
    fs::rename(&old.state, installations.root.join("new-state")).unwrap();
    let paths = installations.paths("new-state", "config");
    let options = RebindOptions {
        rewrite_worktrees: true,
        ..installations.options()
    };

    // Unfinished, it refuses the rebind as a chat under the directory would.
    assert_eq!(
        refusal_text(rebind(&paths, &options)),
        format!(
            "1 chat is still running in directories under the previous state directory {}: \
             {agent}. Finish or cancel these agents from the old location first.",
            old.state.display()
        )
    );

    let mut store = quip_store::Store::open(paths.database()).unwrap();
    let policy = quip_store::AgentPolicy::new("fixture-qwen".into());
    let blobs = quip_store::BlobStore::open(paths.state.join("blobs")).unwrap();
    store
        .execute_agent(
            &quip_types::AgentRequest {
                id: quip_types::CommandId::new(),
                command: quip_types::AgentCommand::Update {
                    id: agent,
                    expected_revision: store.get_agent(agent).unwrap().revision,
                    state: quip_types::AgentState::Cancelled,
                    reason: None,
                    result: None,
                },
            },
            quip_store::AgentActor::User,
            &policy,
            &blobs,
            4,
        )
        .unwrap();
    drop(store);
    let mut planned = None;
    let report = StateGuard::rebind(&paths, &options, |change| {
        planned = Some(change.rewritten_sessions);
        Ok(true)
    })
    .unwrap();
    assert_eq!(planned, Some(1));
    assert_eq!(report.change.unwrap().rewritten_sessions, 1);
    let store = quip_store::Store::open(paths.database()).unwrap();
    assert_eq!(
        store.get_session(agent).unwrap().cwd,
        elsewhere.to_str().unwrap()
    );
    let quip_types::AgentWorkspace::Worktree { directory, .. } =
        store.get_agent(agent).unwrap().workspace
    else {
        panic!("expected a worktree agent");
    };
    assert_eq!(
        directory,
        paths
            .state
            .join("agent-workspaces/worktrees/child")
            .to_str()
            .unwrap()
    );
}

#[test]
fn a_rebind_stopped_after_its_repairs_names_them_and_a_rerun_finishes() {
    let installations = Installations::new();
    let old = installations.bound("old-state", "config");
    install_manifest(
        &old.config,
        &BoundPaths {
            state: old.state.clone(),
            config: old.config.clone(),
        },
    );
    let registration = installations.registration(&old.state);
    install_rendered_registration(
        &registration,
        &service_label(&registration),
        &old.config.join("service/bin/0123456789abcdef/quip"),
    );
    let mut store = quip_store::Store::open(old.database()).unwrap();
    let project = installations.root.join("project");
    let root = create_chat(&mut store, &project);
    let finished = create_chat(&mut store, &old.state.join("scratch"));
    let kept = old.state.join("agent-workspaces/worktrees/kept");
    spawn_worktree(&mut store, &old.state, root.id, &kept, true, 2);
    fs::create_dir_all(&kept).unwrap();
    drop(store);
    fs::rename(&old.state, installations.root.join("new-state")).unwrap();
    let paths = installations.paths("new-state", "config");
    let before = fs::read(paths.state.join(BINDING_FILE)).unwrap();
    let options = RebindOptions {
        remove_stale_service: true,
        rewrite_worktrees: true,
        ..installations.options()
    };
    let quip = format!(
        "quip --state-dir {} --config-dir {}",
        shell_word(&paths.state),
        shell_word(&paths.config)
    );
    let steps = [
        format!(
            "git -C {} worktree repair {}",
            shell_word(&project),
            shell_word(&paths.state.join("agent-workspaces/worktrees/kept"))
        ),
        format!("{quip} daemon install"),
        format!("{quip} start"),
    ];

    let text = refusal_text(
        rebind_with(
            &paths,
            &options,
            &FakeManager::default(),
            |_| Ok(true),
            |_| Err(io::Error::other("injected crash before rename")),
        )
        .map_err(|error| RuntimeError::State(error.to_string())),
    );
    let service = old.config.join("service");
    assert!(
        text.starts_with(&format!(
            "injected crash before rename. Already done: removed the user service registration \
             {}; set {} aside as {}.rebound-",
            registration.display(),
            service.display(),
            service.display(),
        )),
        "{text}"
    );
    // The steps those repairs leave are named, as a rerun may not find them.
    assert!(
        text.ends_with(&format!(
            "; moved 2 chats to {}. Rerun this command to finish, then run:\n  {}",
            paths.state.display(),
            steps.join("\n  ")
        )),
        "{text}"
    );
    assert_eq!(fs::read(paths.state.join(BINDING_FILE)).unwrap(), before);

    // Nothing is left to repair, so the rerun only writes the binding, and
    // still lists the steps from the journal and the service directory set
    // aside for the previous binding.
    let manager = FakeManager::default();
    let change = rebind_with(&paths, &options, &manager, |_| Ok(true), |_| Ok(()))
        .unwrap()
        .change
        .unwrap();
    assert!(manager.commands().is_empty());
    assert_eq!(change.rewritten_sessions, 0);
    assert_eq!(change.removed_service, None);
    assert_eq!(change.service_set_aside, None);
    assert_eq!(change.next_steps, steps);
    let store = quip_store::Store::open(paths.database()).unwrap();
    assert_eq!(
        store.get_session(finished.id).unwrap().cwd,
        paths.state.join("scratch").to_str().unwrap()
    );
    drop(store);
    drop(StateGuard::acquire(&paths).unwrap());
}

#[test]
fn a_service_removed_before_a_config_change_still_asks_for_an_install() {
    let installations = Installations::new();
    let old = installations.bound("state", "config-a");
    let owner = BoundPaths {
        state: old.state.clone(),
        config: old.config.clone(),
    };
    install_manifest(&old.config, &owner);
    let target = installations.paths("state", "config-b");
    let quip = format!(
        "quip --state-dir {} --config-dir {}",
        shell_word(&target.state),
        shell_word(&target.config)
    );

    // The registration is gone, by hand or by a rebind that stopped, but the
    // previous config still holds the service it ran.
    let mut planned = Vec::new();
    let change = StateGuard::rebind(&target, &installations.options(), |change| {
        planned.clone_from(&change.next_steps);
        Ok(true)
    })
    .unwrap()
    .change
    .unwrap();
    assert!(planned.is_empty());
    assert_eq!(
        change.next_steps,
        [format!("{quip} daemon install"), format!("{quip} start")]
    );

    // Back in the first config, a service directory set aside there for
    // another binding than the previous one asks for nothing.
    fs::rename(
        old.config.join("service"),
        old.config.join("service.rebound-1"),
    )
    .unwrap();
    let back = installations.paths("state", "config-a");
    let change = rebind(&back, &installations.options())
        .unwrap()
        .change
        .unwrap();
    assert_eq!(change.previous.config, target.config);
    assert!(change.next_steps.is_empty(), "{:?}", change.next_steps);
}
