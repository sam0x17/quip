use super::*;
use crate::{StateGuard, journal::Job};
use quip_store::Store;
use std::{
    ffi::OsString,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::{sync::OwnedSemaphorePermit, task::JoinHandle, time::timeout};

struct Worker(JoinHandle<()>);

impl Drop for Worker {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Fixture {
    supervisor: Supervisor,
    journal: JournalHandle,
    drop_job_after: Arc<AtomicUsize>,
    completed_jobs: Arc<AtomicUsize>,
    _worker: Worker,
    // Even a regression that accidentally starts an executor cannot contact a model.
    _model_admission: OwnedSemaphorePermit,
    directory: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        Self::with(|_, _| {}).await
    }

    /// A fixture whose paths and configuration `configure` adjusts first.
    async fn with(configure: impl FnOnce(&RuntimePaths, &mut ExecutionConfig)) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(
            directory.path().join("state"),
            directory.path().join("config"),
        )
        .unwrap();
        drop(StateGuard::acquire(&paths).unwrap());
        let (sender, mut receiver) = mpsc::channel::<Job>(64);
        let journal = JournalHandle(sender, None);
        let drop_job_after = Arc::new(AtomicUsize::new(0));
        let discard = drop_job_after.clone();
        let completed_jobs = Arc::new(AtomicUsize::new(0));
        let completed = completed_jobs.clone();
        let mut store = Store::in_memory().unwrap();
        let worker = tokio::spawn(async move {
            while let Some(job) = receiver.recv().await {
                let drop_job = loop {
                    let remaining = discard.load(Ordering::SeqCst);
                    if remaining == 0 {
                        break false;
                    }
                    if discard
                        .compare_exchange(
                            remaining,
                            remaining - 1,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        )
                        .is_ok()
                    {
                        break remaining == 1;
                    }
                };
                if drop_job {
                    // Lose this command before application, then continue serving
                    // reads so finalization can inspect the authoritative epoch.
                    drop(job);
                } else {
                    completed.fetch_add(1, Ordering::SeqCst);
                    job(&mut store);
                }
            }
        });
        let mut config = ExecutionConfig::qwen(
            "http://127.0.0.1:9/v1/chat/completions",
            "supervisor-test",
            std::env::current_exe().unwrap(),
            8192,
            1024,
        )
        .unwrap();
        configure(&paths, &mut config);
        let supervisor = Supervisor::new(config, &paths, journal.clone(), None).unwrap();
        let model_admission = supervisor.admission.clone().acquire_owned().await.unwrap();
        Self {
            supervisor,
            journal,
            drop_job_after,
            completed_jobs,
            _worker: Worker(worker),
            _model_admission: model_admission,
            directory,
        }
    }

    async fn command(&self, command: Command) -> CommandResult {
        self.journal
            .execute_with_disposition(CommandRequest::new(command))
            .await
            .unwrap()
            .outcome
            .result
    }

    async fn begin(&self) -> Run {
        let environment = self
            .supervisor
            .environments
            .save([(OsString::from("SHELL"), OsString::from("/bin/sh"))])
            .unwrap();
        let CommandResult::Session(session) = self
            .command(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: self.directory.path().to_str().unwrap().into(),
                name: "supervisor test".into(),
                environment: Some(environment),
            })
            .await
        else {
            panic!("create_session did not return a session");
        };
        let CommandResult::Run(run) = self
            .command(Command::BeginRun {
                id: RunId::new(),
                session_id: session.id,
                branch_id: session.active_branch,
            })
            .await
        else {
            panic!("begin_run did not return a run");
        };
        run
    }

    async fn pause(&self, lease: RunLease) -> Run {
        let CommandResult::Run(run) = self
            .command(Command::SetRunState {
                lease,
                state: RunState::Paused,
                reason: Some("test pause".into()),
            })
            .await
        else {
            panic!("set_run_state did not return a run");
        };
        run
    }

    fn install_waiting_actor(&mut self, run: &Run) {
        let lease = run.lease();
        let cancellation = Cancellation::new();
        let token = cancellation.clone();
        let journal = self.journal.clone();
        let task = self.supervisor.tasks.spawn(async move {
            token.cancelled().await;
            journal
                .execute_with_disposition(CommandRequest::new(Command::SetRunState {
                    lease,
                    state: RunState::Paused,
                    reason: Some("test cleanup".into()),
                }))
                .await
                .unwrap();
            (lease, Ok(()))
        });
        self.supervisor.active.insert(
            lease.run_id,
            ActiveRun {
                ephemeral: None,
                goal: None,
                session_id: run.session_id,
                branch_id: run.branch_id,
                directory: PathBuf::new(),
                shared_writer: false,
                coordinated_turn: false,
                lease,
                cancellation,
                task: task.id(),
                last_ceiling: None,
            },
        );
    }

    async fn stop(&mut self) {
        for active in self.supervisor.active.values() {
            active.cancellation.cancel();
        }
        while let Some(completion) = self.supervisor.next_completion().await {
            self.supervisor.finished(completion).await.unwrap();
        }
    }
}

#[tokio::test]
async fn resume_waits_for_the_previous_actor_to_return_and_be_reaped() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let run = fixture.begin().await;
        let lease = run.lease();
        let (paused_tx, paused_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let journal = fixture.journal.clone();
        let task = fixture.supervisor.tasks.spawn(async move {
            let outcome = journal
                .execute_with_disposition(CommandRequest::new(Command::SetRunState {
                    lease,
                    state: RunState::Paused,
                    reason: Some("paused before actor return".into()),
                }))
                .await
                .unwrap();
            let CommandResult::Run(paused) = outcome.outcome.result else {
                panic!("pause did not return a run");
            };
            paused_tx.send(paused).unwrap();
            release_rx.await.unwrap();
            (lease, Ok(()))
        });
        fixture.supervisor.active.insert(
            run.id,
            ActiveRun {
                ephemeral: None,
                goal: None,
                session_id: run.session_id,
                branch_id: run.branch_id,
                directory: PathBuf::new(),
                shared_writer: false,
                coordinated_turn: false,
                lease,
                cancellation: Cancellation::new(),
                task: task.id(),
                last_ceiling: None,
            },
        );

        let paused = paused_rx.await.unwrap();
        let request = CommandRequest::new(Command::ResumeRun {
            run_id: run.id,
            expected_epoch: paused.epoch,
        });
        let error = fixture
            .supervisor
            .start(request.clone(), true, None)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Busy);
        assert_eq!(fixture.supervisor.active[&run.id].lease, lease);
        assert_eq!(fixture.journal.get_run(run.id).await.unwrap(), paused);
        let lookup = request.clone();
        assert!(
            fixture
                .journal
                .call(move |store| store.replay_command(&lookup))
                .await
                .unwrap()
                .is_none(),
            "a rejected resume must not consume its durable command ID"
        );

        release_tx.send(()).unwrap();
        let completion = fixture.supervisor.next_completion().await.unwrap();
        fixture.supervisor.finished(completion).await.unwrap();
        assert!(!fixture.supervisor.active.contains_key(&run.id));

        let ServerResult::Command(receipt) =
            fixture.supervisor.start(request, true, None).await.unwrap()
        else {
            panic!("resume did not return its receipt");
        };
        let CommandResult::Run(resumed) = receipt.result else {
            panic!("resume receipt did not contain a run");
        };
        assert!(resumed.epoch > paused.epoch);
        assert_eq!(fixture.supervisor.active[&run.id].lease, resumed.lease());
        fixture.stop().await;
    })
    .await
    .expect("resume/reap ownership regression must not hang");
}

#[tokio::test]
async fn stale_success_and_failure_cannot_retire_or_fence_a_new_epoch() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let original = fixture.begin().await;
        let paused = fixture.pause(original.lease()).await;
        let CommandResult::Run(resumed) = fixture
            .command(Command::ResumeRun {
                run_id: original.id,
                expected_epoch: paused.epoch,
            })
            .await
        else {
            panic!("resume did not return a run");
        };
        fixture.install_waiting_actor(&resumed);
        let before = fixture
            .journal
            .call(|store| store.last_event_sequence())
            .await
            .unwrap();

        for result in [Ok(()), Err("obsolete actor failed".into())] {
            fixture
                .supervisor
                .finished(TaskCompletion::Turn(Ok((original.lease(), result))))
                .await
                .unwrap();
            let active = &fixture.supervisor.active[&original.id];
            assert_eq!(active.lease, resumed.lease());
            assert!(!active.cancellation.is_cancelled());
            assert_eq!(fixture.journal.get_run(original.id).await.unwrap(), resumed);
            assert_eq!(
                fixture
                    .journal
                    .call(|store| store.last_event_sequence())
                    .await
                    .unwrap(),
                before,
                "stale completion must not emit a fence for the current actor"
            );
        }
        fixture.stop().await;
    })
    .await
    .expect("stale-completion regression must not hang");
}

#[tokio::test]
async fn failed_fallback_write_retains_ownership_until_a_fence_is_persisted() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let run = fixture.begin().await;
        let lease = run.lease();
        let task = fixture
            .supervisor
            .tasks
            .spawn(async move { (lease, Err("synthetic actor failure".into())) });
        fixture.supervisor.active.insert(
            run.id,
            ActiveRun {
                ephemeral: None,
                goal: None,
                session_id: run.session_id,
                branch_id: run.branch_id,
                directory: PathBuf::new(),
                shared_writer: false,
                coordinated_turn: false,
                lease,
                cancellation: Cancellation::new(),
                task: task.id(),
                last_ceiling: None,
            },
        );
        let completion = fixture.supervisor.next_completion().await.unwrap();
        let completed_before = fixture.completed_jobs.load(Ordering::SeqCst);
        // Finalization reads the current pause intent, attempts its fence, and
        // rereads the epoch after a failed write. Drop only that middle job.
        fixture.drop_job_after.store(2, Ordering::SeqCst);

        assert!(fixture.supervisor.finished(completion).await.is_err());
        assert_eq!(fixture.drop_job_after.load(Ordering::SeqCst), 0);
        assert_eq!(
            fixture.completed_jobs.load(Ordering::SeqCst) - completed_before,
            2,
            "both authoritative reads must succeed around the lost fence write"
        );
        assert_eq!(fixture.supervisor.active[&run.id].lease, lease);
        assert_eq!(fixture.journal.get_run(run.id).await.unwrap(), run);

        fixture
            .supervisor
            .finished(TaskCompletion::Turn(Ok((
                lease,
                Err("retry durable actor fence".into()),
            ))))
            .await
            .unwrap();
        assert!(!fixture.supervisor.active.contains_key(&run.id));
        let persisted = fixture.journal.get_run(run.id).await.unwrap();
        assert_eq!(persisted.state, RunState::Interrupted);
        assert!(persisted.epoch > lease.epoch);
    })
    .await
    .expect("failed-finalization regression must not hang");
}

#[tokio::test]
async fn forced_stop_persists_every_pause_before_signalling_any_executor() {
    use crate::lifecycle::{Lifecycle, LifecycleControl};
    let mut fixture = Fixture::new().await;
    let first = fixture.begin().await;
    let second = fixture.begin().await;
    let ids = [first.id, second.id];
    for run in [&first, &second] {
        let lease = run.lease();
        let cancellation = Cancellation::new();
        let token = cancellation.clone();
        let journal = fixture.journal.clone();
        let task = fixture.supervisor.tasks.spawn(async move {
            token.cancelled().await;
            for id in ids {
                let current = journal.get_run(id).await.unwrap();
                assert!(
                    current.pause_requested,
                    "every intent must precede cancellation"
                );
                assert_eq!(current.pause_reason.as_deref(), Some("user_requested_stop"));
            }
            journal
                .execute_with_disposition(CommandRequest::new(Command::SetRunState {
                    lease,
                    state: RunState::Paused,
                    reason: Some("executor cleanup".into()),
                }))
                .await
                .unwrap();
            (lease, Ok(()))
        });
        fixture.supervisor.active.insert(
            lease.run_id,
            ActiveRun {
                ephemeral: None,
                goal: None,
                session_id: run.session_id,
                branch_id: run.branch_id,
                directory: PathBuf::new(),
                shared_writer: false,
                coordinated_turn: false,
                lease,
                cancellation,
                task: task.id(),
                last_ceiling: None,
            },
        );
    }
    let mut lifecycle = Lifecycle::new(DaemonIdentity {
        instance_id: CommandId::new(),
        pid: std::process::id(),
        state_dir: fixture.directory.path().join("state"),
        config_dir: fixture.directory.path().join("config"),
        executable: std::env::current_exe().unwrap(),
        service_id: None,
    });
    let ticket = ShutdownTicket::new(&lifecycle.status(), true);
    let pending = lifecycle.admission.enter().unwrap();
    let (reply, response) = oneshot::channel();
    let (_written, write_complete) = oneshot::channel();
    lifecycle
        .handle(
            LifecycleControl {
                command: LifecycleCommand::Prepare { ticket },
                reply,
                written: write_complete,
            },
            &fixture.journal,
            Some(&fixture.supervisor),
            None,
        )
        .await;
    assert!(matches!(
        response.await.unwrap().unwrap(),
        ServerResult::Lifecycle(_)
    ));
    lifecycle
        .advance(&fixture.journal, Some(&fixture.supervisor))
        .await;
    for active in fixture.supervisor.active.values() {
        assert!(!active.cancellation.is_cancelled());
        assert!(
            !fixture
                .journal
                .get_run(active.lease.run_id)
                .await
                .unwrap()
                .pause_requested
        );
    }
    drop(pending);
    lifecycle
        .advance(&fixture.journal, Some(&fixture.supervisor))
        .await;
    assert_eq!(
        lifecycle.status().operation.unwrap().phase,
        ShutdownPhase::Draining
    );
    while let Some(completion) = fixture.supervisor.next_completion().await {
        fixture.supervisor.finished(completion).await.unwrap();
    }
    lifecycle
        .advance(&fixture.journal, Some(&fixture.supervisor))
        .await;
    assert_eq!(
        lifecycle.status().operation.unwrap().phase,
        ShutdownPhase::Prepared
    );
    for id in ids {
        let run = fixture.journal.get_run(id).await.unwrap();
        assert_eq!(run.state, RunState::Paused);
        assert_eq!(run.reason.as_deref(), Some("user_requested_stop"));
    }
}

#[tokio::test]
async fn forced_stop_storage_failure_keeps_admission_closed_without_cancelling() {
    use crate::lifecycle::{Lifecycle, LifecycleControl};
    let mut fixture = Fixture::new().await;
    let run = fixture.begin().await;
    fixture.install_waiting_actor(&run);
    let mut lifecycle = Lifecycle::new(DaemonIdentity {
        instance_id: CommandId::new(),
        pid: std::process::id(),
        state_dir: fixture.directory.path().join("state"),
        config_dir: fixture.directory.path().join("config"),
        executable: std::env::current_exe().unwrap(),
        service_id: None,
    });
    let ticket = ShutdownTicket::new(&lifecycle.status(), true);
    let (reply, response) = oneshot::channel();
    let (_written, write_complete) = oneshot::channel();
    lifecycle
        .handle(
            LifecycleControl {
                command: LifecycleCommand::Prepare { ticket },
                reply,
                written: write_complete,
            },
            &fixture.journal,
            Some(&fixture.supervisor),
            None,
        )
        .await;
    response.await.unwrap().unwrap();
    fixture.drop_job_after.store(1, Ordering::SeqCst);
    lifecycle
        .advance(&fixture.journal, Some(&fixture.supervisor))
        .await;
    assert_eq!(
        lifecycle.status().operation.unwrap().phase,
        ShutdownPhase::Failed
    );
    assert!(!lifecycle.admission.is_open());
    assert!(
        !fixture.supervisor.active[&run.id]
            .cancellation
            .is_cancelled()
    );
    assert!(
        !fixture
            .journal
            .get_run(run.id)
            .await
            .unwrap()
            .pause_requested
    );
    fixture.stop().await;
}

#[test]
fn image_token_estimates_follow_the_backend_quip_manages() {
    let endpoint = || EndpointConfig::new("http://127.0.0.1:9/v1/chat/completions").unwrap();
    let helper = std::env::current_exe().unwrap();
    let images = |config: ExecutionConfig| config.provider.profile().image_tokens;
    assert_eq!(
        images(
            ExecutionConfig::qwen_with_endpoint(
                endpoint(),
                "external",
                helper.clone(),
                32_768,
                4_096
            )
            .unwrap()
        ),
        ImageTokenProfile::Qwen4Conservative,
        "an external endpoint may skip oMLX's 2048-pixel downscale"
    );
    assert_eq!(
        images(
            ExecutionConfig::omlx_with_endpoint(
                endpoint(),
                "managed",
                helper.clone(),
                32_768,
                4_096
            )
            .unwrap()
        ),
        ImageTokenProfile::Qwen4Omlx
    );
    assert_eq!(
        images(
            ExecutionConfig::llama_with_endpoint(endpoint(), "managed", helper, 32_768, 4_096)
                .unwrap()
        ),
        ImageTokenProfile::Qwen4LlamaCpp
    );
}

/// Whether `signal` holds a notification, which this takes.
async fn take_notification(signal: &tokio::sync::Notify) -> bool {
    tokio::select! {
        biased;
        () = signal.notified() => true,
        () = std::future::ready(()) => false,
    }
}

/// A root chat's MCP and extension adapters exist with nothing enabled, but
/// add the chat to the daemon's tables, which keep its reap tick running,
/// only once a definition list finds a server or extension enabled. Each
/// addition wakes the daemon's loop, since a turn adds it from its own task.
#[tokio::test]
async fn root_chats_join_the_tool_tables_only_once_something_is_enabled() {
    use crate::settings::{ExtensionSettings, McpServerSettings};
    const SERVER: &str = r#"
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"method":"initialize"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"notes","version":"1"}}}\n' "$id";;
      *'"method":"tools/list"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"write_note","inputSchema":{"type":"object"}}]}}\n' "$id";;
    esac
done
"#;
    const EXTENSION: &str = r#"
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"type":"hello"'*)
        printf '%s\n' '{"type":"hello","protocol":1,"extension":{"name":"fake","version":"1"},"capabilities":["tools","commands"]}';;
      *'"type":"describe"'*)
        printf '{"type":"manifest","id":%s,"manifest":{"tools":[{"name":"echo","description":"Echo","parameters":{"type":"object"}}],"commands":[]}}\n' "$id";;
      *'"type":"shutdown"'*)
        exit 0;;
    esac
done
"#;
    let mut fixture = Fixture::new().await;
    let cwd = fixture.directory.path().canonicalize().unwrap();
    let environment = [(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))];
    let (session, lease) = (
        SessionId::new(),
        RunLease {
            run_id: RunId::new(),
            epoch: 1,
        },
    );
    let cancellation = Cancellation::new();
    let mcp = fixture
        .supervisor
        .mcp
        .for_turn(session, lease, &environment, false);
    let extensions =
        fixture
            .supervisor
            .extensions
            .for_turn(session, lease, &cwd, &environment, false);
    for tools in [&mcp, &extensions] {
        assert!(tools.definitions(&cancellation).await.is_empty());
        assert_eq!(tools.revision(), None);
    }
    assert!(!fixture.supervisor.has_tool_sessions());
    let signal = fixture.supervisor.tool_signal();
    assert!(!take_notification(&signal).await);

    let mut settings = crate::Settings::default();
    settings.mcp.servers.insert(
        "notes".into(),
        McpServerSettings::Stdio {
            enabled: true,
            executable: "/bin/sh".into(),
            cwd: cwd.clone(),
            args: vec!["-c".into(), SERVER.into()],
            inherit_environment: None,
        },
    );
    let mut extension = ExtensionSettings::new("/bin/sh");
    extension.enabled = true;
    extension.args = vec!["-c".into(), EXTENSION.into()];
    settings.extensions.insert("fake", extension);
    let store = crate::SettingsStore::open(fixture.directory.path().join("config")).unwrap();
    let snapshot = store.initialize(settings).unwrap();
    let revisions = (mcp.revision(), extensions.revision());
    assert!(revisions.0.is_some() && revisions.1.is_some());
    let mut settings = snapshot.settings;
    settings.system_prompt = "Answer briefly.".into();
    store.update(&snapshot.stamp, settings).unwrap();
    assert_eq!(
        (mcp.revision(), extensions.revision()),
        revisions,
        "an unrelated save"
    );
    assert!(
        !fixture.supervisor.has_tool_sessions(),
        "a revision is read from settings and starts nothing"
    );

    let names = |tools: Vec<ToolDefinition>| -> Vec<String> {
        tools.into_iter().map(|tool| tool.name).collect()
    };
    assert_eq!(
        names(mcp.definitions(&cancellation).await),
        ["mcp__notes__write_note"]
    );
    assert!(fixture.supervisor.mcp.has_chats());
    assert!(take_notification(&signal).await, "the MCP entry");
    assert!(!fixture.supervisor.extensions.has_chats());
    assert_eq!(
        names(extensions.definitions(&cancellation).await),
        ["ext__fake__echo"]
    );
    assert!(fixture.supervisor.extensions.has_chats());
    assert!(take_notification(&signal).await, "the extension entry");
    mcp.definitions(&cancellation).await;
    extensions.definitions(&cancellation).await;
    assert!(
        !take_notification(&signal).await,
        "a chat already in the table"
    );

    drop((mcp, extensions));
    fixture.supervisor.mcp.shutdown().await.unwrap();
    fixture.supervisor.extensions.shutdown().await.unwrap();
    assert!(!fixture.supervisor.has_tool_sessions());
    fixture.stop().await;
}

const NO_SHELL: AgentPermissions = AgentPermissions {
    shell: false,
    ..AgentPermissions::FULL
};

/// Saves `permissions` as the agent permissions in the settings in `config`.
fn save_permissions(config: &std::path::Path, permissions: AgentPermissions) {
    let store = crate::SettingsStore::open(config).unwrap();
    let snapshot = store.load().unwrap();
    let mut settings = snapshot.settings;
    settings.agents.permissions = permissions;
    store.update(&snapshot.stamp, settings).unwrap();
}

/// A chat with a goal, under saved settings that keep shell commands from
/// it.
struct PermissionGoal {
    fixture: Fixture,
    session: SessionId,
    goal: GoalId,
}

impl PermissionGoal {
    async fn new() -> Self {
        let mut fixture = Fixture::with(|paths, config| {
            crate::SettingsStore::open(&paths.config)
                .unwrap()
                .initialize(crate::Settings {
                    agents: AgentSettings {
                        permissions: NO_SHELL,
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .unwrap();
            config.agents_from_settings = true;
        })
        .await;
        let CommandResult::Session(session) = fixture
            .command(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: fixture.directory.path().to_str().unwrap().into(),
                name: "permission watch".into(),
                environment: None,
            })
            .await
        else {
            panic!("create_session did not return a session");
        };
        let id = CommandId::new();
        fixture
            .supervisor
            .control_goal(GoalRequest {
                id,
                session_id: session.id,
                command: GoalUserCommand::Create {
                    spec: GoalSpec {
                        objective: "Run the checks.".into(),
                        criteria: Vec::new(),
                    },
                },
            })
            .await
            .unwrap();
        Self {
            fixture,
            session: session.id,
            goal: GoalId(id.0),
        }
    }

    fn config(&self) -> PathBuf {
        self.fixture.directory.path().join("config")
    }

    /// Blocks the goal's first work item on shell commands, as a settlement
    /// would.
    async fn block(&self) {
        let (blobs, goal) = (self.fixture.supervisor.blobs.clone(), self.goal);
        self.fixture
            .journal
            .call(move |store| {
                goals::block_work(
                    store,
                    &blobs,
                    goal,
                    quip_agent::goals::BlockReason::Permission {
                        permission: "shell".into(),
                        next_action: "Needs shell commands.".into(),
                    },
                )
            })
            .await
            .unwrap();
    }

    /// Gives the goal a second work item, ready to run.
    async fn add_work(&self) {
        let (blobs, goal) = (self.fixture.supervisor.blobs.clone(), self.goal);
        self.fixture
            .journal
            .call(move |store| goals::register_work(store, &blobs, goal))
            .await
            .unwrap();
    }

    async fn view(&self) -> GoalView {
        let (blobs, session, goal) = (
            self.fixture.supervisor.blobs.clone(),
            self.session,
            self.goal,
        );
        self.fixture
            .journal
            .call(move |store| Ok(goals::get_goal(store, &blobs, session, Some(goal))?.unwrap()))
            .await
            .unwrap()
    }

    async fn status(&self) -> GoalStatusKind {
        self.view().await.record.checkpoint.status
    }

    /// Whether each work item waits for a permission, in their order.
    async fn waiting(&self) -> Vec<bool> {
        let (blobs, goal) = (self.fixture.supervisor.blobs.clone(), self.goal);
        let work = self
            .fixture
            .journal
            .call(move |store| goals::work_availability(store, &blobs, goal))
            .await
            .unwrap();
        work.iter()
            .map(|availability| {
                matches!(
                    availability,
                    quip_agent::goals::WorkAvailability::Blocked {
                        reason: quip_agent::goals::BlockReason::Permission { .. }
                    }
                )
            })
            .collect()
    }

    /// Applies the user's `command` to the goal as it is now.
    async fn control(&mut self, command: impl FnOnce(GoalTarget) -> GoalUserCommand) {
        let record = self.view().await.record;
        let target = GoalTarget {
            id: record.id,
            revision: record.revision,
        };
        self.fixture
            .supervisor
            .control_goal(GoalRequest {
                id: CommandId::new(),
                session_id: self.session,
                command: command(target),
            })
            .await
            .unwrap();
    }

    fn watching(&self) -> bool {
        self.fixture.supervisor.watching_settings()
    }

    async fn tick(&mut self) {
        self.fixture.supervisor.watch_settings().await.unwrap();
    }
}

/// A grant saved right after the wake check read the settings, which the
/// check does not see, readies the work at the watch's next tick: the file's
/// key differs from the one read before the check, and the permissions it
/// reads as differ from those the check read. The test saves it there and
/// runs the check and the tick itself, so no timer decides.
#[tokio::test]
async fn a_grant_right_after_a_permission_wake_check_read_the_settings_readies_the_work_at_the_next_tick()
 {
    let mut goal = PermissionGoal::new().await;
    goal.block().await;
    // The check after a settlement leaves the work waiting and arms the
    // watch, which a tick without a change leaves armed.
    goal.fixture
        .supervisor
        .wake_permission_goals()
        .await
        .unwrap();
    assert!(goal.watching());
    goal.tick().await;
    assert!(goal.watching());
    assert_eq!(goal.status().await, GoalStatusKind::Blocked);

    let config = goal.config();
    goal.fixture
        .supervisor
        .check_permission_goals(|| save_permissions(&config, AgentPermissions::FULL))
        .await
        .unwrap();
    assert_eq!(
        goal.status().await,
        GoalStatusKind::Blocked,
        "the check read the settings before the grant"
    );
    assert!(goal.watching());
    goal.tick().await;
    assert_eq!(goal.status().await, GoalStatusKind::Running);
    assert!(!goal.watching());
    assert!(goal.fixture.supervisor.goal_wake_at.is_some());
}

/// No watch sees a grant made while the goal was cancelled, so reopening
/// it checks its work against the settings.
#[tokio::test]
async fn a_grant_while_a_goal_is_cancelled_readies_its_work_when_it_reopens() {
    let mut goal = PermissionGoal::new().await;
    goal.block().await;
    goal.fixture
        .supervisor
        .wake_permission_goals()
        .await
        .unwrap();
    assert!(goal.watching());
    goal.control(|target| GoalUserCommand::Cancel { target })
        .await;
    save_permissions(&goal.config(), AgentPermissions::FULL);
    goal.tick().await;
    assert!(!goal.watching(), "a cancelled goal waits for nothing");
    goal.control(|target| GoalUserCommand::Reopen { target })
        .await;
    assert_eq!(goal.status().await, GoalStatusKind::Running);
    assert_eq!(goal.waiting().await, [false]);
    assert!(!goal.watching());
}

/// A paused goal stays paused after a grant. Resuming it checks its work
/// against the settings even when other work runs, so work that waited for
/// the grant runs too, and work that still waits arms the watch again.
#[tokio::test]
async fn a_grant_while_a_goal_is_paused_readies_its_work_when_it_resumes() {
    let mut goal = PermissionGoal::new().await;
    goal.add_work().await;
    goal.block().await;
    goal.fixture
        .supervisor
        .wake_permission_goals()
        .await
        .unwrap();
    assert!(goal.watching());
    assert_eq!(goal.status().await, GoalStatusKind::Running);

    goal.control(|target| GoalUserCommand::Pause { target })
        .await;
    goal.control(|target| GoalUserCommand::Resume {
        target,
        retry_item: None,
    })
    .await;
    assert_eq!(goal.waiting().await, [true, false]);
    assert!(goal.watching(), "work that still waits arms the watch");

    goal.control(|target| GoalUserCommand::Pause { target })
        .await;
    save_permissions(&goal.config(), AgentPermissions::FULL);
    goal.tick().await;
    assert_eq!(goal.status().await, GoalStatusKind::Paused);
    assert!(!goal.watching(), "a paused goal waits for nothing");
    goal.control(|target| GoalUserCommand::Resume {
        target,
        retry_item: None,
    })
    .await;
    assert_eq!(goal.status().await, GoalStatusKind::Running);
    assert_eq!(goal.waiting().await, [false, false]);
    assert!(!goal.watching());
}

/// Removing the settings file brings back the defaults, full access, once
/// it has been gone for a second. The file's key changes only when it goes,
/// so the watch also compares the permissions the settings read as.
#[tokio::test]
async fn removing_the_settings_file_readies_the_work_once_the_defaults_apply() {
    let mut goal = PermissionGoal::new().await;
    goal.block().await;
    goal.fixture
        .supervisor
        .wake_permission_goals()
        .await
        .unwrap();
    let removed = std::time::Instant::now();
    std::fs::remove_file(goal.config().join("settings.toml")).unwrap();
    goal.tick().await;
    if removed.elapsed() < Duration::from_millis(900) {
        // An editor that renames the file away writes it again in less.
        assert_eq!(goal.status().await, GoalStatusKind::Blocked);
        assert!(goal.watching());
    }
    timeout(Duration::from_secs(5), async {
        while goal.status().await != GoalStatusKind::Running {
            tokio::time::sleep(Duration::from_millis(100)).await;
            goal.tick().await;
        }
    })
    .await
    .expect("the defaults ready the work");
    assert!(!goal.watching());
}
