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

pub(super) struct Fixture {
    pub(super) supervisor: Supervisor,
    pub(super) journal: JournalHandle,
    drop_job_after: Arc<AtomicUsize>,
    completed_jobs: Arc<AtomicUsize>,
    _worker: Worker,
    // Even a regression that accidentally starts an executor cannot contact a model.
    _model_admission: OwnedSemaphorePermit,
    pub(super) directory: tempfile::TempDir,
}

#[tokio::test]
async fn automatic_root_limits_use_all_external_inference_slots() {
    for (slots, children, descendants) in [(1, 4, 20), (8, 16, 20), (16, 32, 32)] {
        let fixture = Fixture::with(|_, config| config.inference_slots = slots).await;
        let coordination = &fixture.supervisor.coordination;
        let policy = coordination.policy(coordination.settings());
        assert_eq!(policy.root_fan_out.unwrap().get(), children);
        assert_eq!(policy.root_descendants.get(), descendants);
    }
}

#[tokio::test]
async fn a_saved_model_switch_rechecks_due_wakes_with_the_engine_stopped() {
    let fixture = Fixture::with(|_, config| {
        config.skill_settings.enabled = false;
        config.configure_chat_models("test", ["supervisor-test", "other"]);
        config.engine_routes = Some(Arc::new(crate::engine::EngineRoutes::unpublished(config)));
    })
    .await;
    let session_id = fixture.begin().await.session_id;
    let supervisor = &fixture.supervisor;
    assert!(!supervisor.engine_available());
    let signal = supervisor.agent_signal();
    let update = ChatModelUpdate {
        session_id,
        expected_revision: ChatModelPreferences::default().revision,
        change: ChatModelChange::Model("other".into()),
    };
    let save = |change| supervisor.chat_models(session_id, change, None, Arc::default());
    // A catalog read and a stale edit must leave the scheduler asleep.
    save(None).await.unwrap();
    let mut stale = update.clone();
    stale.expected_revision += 1;
    assert!(save(Some(stale)).await.is_err());
    assert!(
        timeout(Duration::from_millis(20), signal.notified())
            .await
            .is_err()
    );
    save(Some(update)).await.unwrap();
    timeout(Duration::from_secs(1), signal.notified())
        .await
        .unwrap();
    let saved = fixture
        .journal
        .call(move |store| store.chat_model_preferences(session_id))
        .await
        .unwrap();
    assert_eq!(saved.model.as_deref(), Some("other"));
}

#[tokio::test]
async fn stopped_engine_admits_only_external_children_and_their_mail_deadline() {
    let mut fixture = Fixture::with(|_, config| {
        config.skill_settings.enabled = false;
        config.engine_routes = Some(Arc::new(crate::engine::EngineRoutes::unpublished(config)));
    })
    .await;
    let run = fixture.begin().await;
    let local = coordinated_child(&fixture, &run).await;
    // An older child inherits its parent's chat selection but records
    // the local daemon's id. Eligibility follows the saved selection.
    let parent = run.session_id;
    fixture
        .journal
        .call(move |store| {
            store.set_chat_model_preferences(
                parent,
                ChatModelPreferences {
                    model: Some("claude/fixture".into()),
                    ..Default::default()
                },
                crate::now_ms(),
            )
        })
        .await
        .unwrap();
    let remote = coordinated_child(&fixture, &run).await;
    let supervisor = &mut fixture.supervisor;
    assert!(!supervisor.engine_available());
    supervisor.agent_wake_at = Some(5);
    assert_eq!(supervisor.agent_deadline(), Some(5));
    supervisor.config.max_active_runs = 1;
    supervisor.schedule_agents().await.unwrap();
    assert_eq!(supervisor.active.len(), 1);
    assert_eq!(
        supervisor.active.values().next().unwrap().session_id,
        remote
    );
    assert!(supervisor.agent_wake_at.is_none());
    supervisor.agent_wake_at = Some(10);
    assert!(supervisor.agent_deadline().is_none());
    assert_eq!(
        fixture
            .journal
            .call(move |store| store.get_agent(local))
            .await
            .unwrap()
            .state,
        AgentState::Pending
    );
}

async fn mac_row_fixture(model: &str, rows: crate::capacity::elastic::rows_check::Rows) -> Fixture {
    use crate::{
        capacity::{ContextCapacity, MeasuredCapacity},
        engine::{EngineRoutes, omlx::ManagedInference},
    };
    Fixture::with(|_, config| {
        config.configure_chat_models("oMLX", [model]);
        config.policy = CompactionPolicy::for_capacity(rows.window, 4096).unwrap();
        config.capacity = ContextCapacity::configured(rows.window);
        config.capacity.measured = Some(MeasuredCapacity {
            tokens: rows.window,
            at_ms: 1,
        });
        config.managed_inference = Some(ManagedInference::checked_row_fixture(rows));
        let capacity = Arc::new(GenerationCapacity::new(config));
        config.engine_routes = Some(Arc::new(EngineRoutes::launched(
            config.managed_inference.take().unwrap(),
            capacity,
        )));
    })
    .await
}

#[tokio::test]
async fn child_capacity_ignores_a_prompt_only_the_parent_launched_with() {
    use crate::capacity::elastic::rows_check::Rows;
    let fixture = mac_row_fixture("qwen4-abliterated", Rows::new(4, 131_072).unwrap()).await;
    let supervisor = &fixture.supervisor;
    let mut turn = supervisor.turn_settings();
    let children = |turn: &TurnSettings| {
        supervisor
            .chat_inference_for(&fixture.journal, turn)
            .child_models()[0]["child_context"]
            .clone()
    };
    let expected = children(&turn);
    assert!(expected["minimum_window_tokens"].as_u64().is_some());
    turn.launch = Arc::new(LaunchResources {
        append_system_prompt: "larger prompt ".repeat(60_000),
        ..Default::default()
    });
    assert_eq!(children(&turn), expected);
}

#[tokio::test]
async fn child_capacity_reports_checked_mac_rows_only_on_the_ordinary_worker() {
    use crate::capacity::elastic::rows_check::Rows;

    const MODEL: &str = "qwen4-abliterated";
    let rows = Rows::new(4, 131_072).unwrap();
    let fixture = mac_row_fixture(MODEL, rows).await;
    let session = fixture.begin().await.session_id;
    let supervisor = &fixture.supervisor;
    let routes = supervisor.config.engine_routes.as_ref().unwrap();
    let chat = supervisor.chat_inference_for(&fixture.journal, &supervisor.turn_settings());
    let policy = || {
        supervisor
            .coordination
            .policy(supervisor.coordination.settings())
    };
    let status = chat.child_capacity(session, policy).await.unwrap();
    assert_eq!(status["additional_agents"]["parallel_now"], 4);
    assert_eq!(status["additional_agents"]["including_queued"], 8);
    let mut limited = policy();
    limited.root_fan_out = std::num::NonZeroU16::new(1);
    let capped = chat
        .child_capacity(session, || limited.clone())
        .await
        .unwrap();
    assert_eq!(capped["additional_agents"]["including_queued"], 1);
    assert_eq!(capped["additional_agents"]["parallel_now"], 1);
    let first = std::cell::Cell::new(true);
    let changed = chat
        .child_capacity(session, || {
            if first.replace(false) {
                policy()
            } else {
                limited.clone()
            }
        })
        .await
        .unwrap();
    assert_eq!(changed, capped);
    let first = std::cell::Cell::new(true);
    let denied = chat
        .child_capacity(session, || {
            let mut current = policy();
            current.root_permissions.spawn = first.replace(false);
            current
        })
        .await
        .unwrap();
    assert_eq!(denied["additional_agents"]["parallel_now"], 0);
    assert_eq!(denied["additional_agents"]["including_queued"], 0);
    assert!(
        chat.child_capacity(session, || {
            if first.replace(!first.get()) {
                policy()
            } else {
                limited.clone()
            }
        })
        .await
        .is_err()
    );
    {
        let _transition = routes.hold_transition();
        let held = chat.child_capacity(session, policy).await.unwrap();
        assert!(held["additional_agents"]["parallel_now"].is_null());
        assert_eq!(held["additional_agents"]["including_queued"], 8);
    }
    assert_eq!(chat.child_capacity(session, policy).await.unwrap(), status);
    assert_eq!(status["chats_at_once"], 4);
    assert_eq!(status["full_windows_at_once"], 4);
    assert!(status.get("pool_tokens").is_none());
    assert!(status.get("fixed_row_window").is_none());
    let children = &status["parallel_children"];
    assert_eq!(children["parent_window_tokens"], rows.window);
    assert_eq!(children["by_window"][0]["while_parent_waits"], 4);
    assert_eq!(children["by_window"][0]["alongside_parent"], 3);
    assert!(children["note"].as_str().unwrap().contains("fixed Mac row"));
    // An explicit full-window request would leave the ordinary pool.
    fixture
        .journal
        .call(move |store| {
            store.set_chat_model_preferences(
                session,
                ChatModelPreferences {
                    context_tokens: Some(quip_types::FULL_CONTEXT_TOKENS),
                    ..Default::default()
                },
                crate::now_ms(),
            )
        })
        .await
        .unwrap();
    let dedicated = chat.child_capacity(session, policy).await.unwrap();
    assert!(dedicated["additional_agents"]["parallel_now"].is_null());
    assert!(dedicated.get("parallel_children").is_none());
    assert!(dedicated.get("full_windows_at_once").is_none());
    routes.withdraw(MODEL);
    assert!(chat.child_capacity(session, policy).await.is_err());
}

#[tokio::test]
async fn an_agent_list_keeps_the_children_when_a_worker_changes_or_a_model_disappears() {
    use crate::capacity::elastic::rows_check::Rows;
    const MODEL: &str = "qwen4-abliterated";
    let fixture = mac_row_fixture(MODEL, Rows::new(4, 131_072).unwrap()).await;
    let run = fixture.begin().await;
    let child = coordinated_child(&fixture, &run).await;
    let supervisor = &fixture.supervisor;
    let routes = supervisor.config.engine_routes.as_ref().unwrap();
    let list = || supervisor.agent_estimate(run.session_id).unwrap();
    let ordinary = list().await.unwrap();
    assert_eq!(ordinary.parallel_now, Some(4));
    assert_eq!(ordinary.including_queued, 7);
    {
        let _transition = routes.hold_transition();
        let held = list().await.unwrap();
        assert_eq!(held.parallel_now, None);
        assert_eq!(held.including_queued, 7);
    }
    routes.withdraw(MODEL);
    assert!(list().await.is_none());
    let agents = fixture
        .journal
        .call(move |store| store.list_agents(run.session_id, None, 9))
        .await
        .unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].id, child);
}

#[tokio::test]
async fn an_agent_estimate_does_not_refresh_an_unlisted_default() {
    use crate::capacity::elastic::rows_check::Rows;
    let fixture = mac_row_fixture("qwen4-abliterated", Rows::new(4, 131_072).unwrap()).await;
    let session = fixture.begin().await.session_id;
    let supervisor = &fixture.supervisor;
    let routes = supervisor.config.engine_routes.as_ref().unwrap();
    let mut turn = supervisor.turn_settings();
    turn.default_model = Some("qwen4-standard".into());
    let inference = supervisor.chat_inference_for(&fixture.journal, &turn);
    assert!(!routes.take_reread());
    let report = inference
        .child_capacity(session, || {
            supervisor
                .coordination
                .policy(supervisor.coordination.settings())
        })
        .await
        .unwrap();
    assert_eq!(report["model"], "qwen4-abliterated");
    assert!(!routes.take_reread());
}

#[tokio::test]
async fn the_agent_page_does_not_substitute_a_local_model_for_an_external_selection() {
    let fixture = Fixture::new().await;
    let session = fixture.begin().await.session_id;
    fixture
        .journal
        .call(move |store| {
            store.set_chat_model_preferences(
                session,
                ChatModelPreferences {
                    model: Some("claude/fixture".into()),
                    ..Default::default()
                },
                crate::now_ms(),
            )
        })
        .await
        .unwrap();
    assert!(
        fixture
            .supervisor
            .agent_estimate(session)
            .unwrap()
            .await
            .is_none()
    );
}

#[tokio::test]
async fn child_capacity_rechecks_the_worker_after_reading_parent_context() {
    use crate::{capacity::elastic::rows_check::Rows, engine::omlx::ManagedInference};

    #[derive(Clone, Copy, Debug)]
    enum Change {
        DedicatedWindow,
        TurnBoundary,
        RequestBoundary,
        Probe,
        Draining,
        Relaunch,
        ModelRemoval,
    }
    const MODEL: &str = "qwen4-abliterated";
    let rows = Rows::new(4, 131_072).unwrap();
    for change in [
        Change::DedicatedWindow,
        Change::TurnBoundary,
        Change::RequestBoundary,
        Change::Probe,
        Change::Draining,
        Change::Relaunch,
        Change::ModelRemoval,
    ] {
        let fixture = mac_row_fixture(MODEL, rows).await;
        let session = fixture.begin().await.session_id;
        let supervisor = &fixture.supervisor;
        let routes = supervisor.config.engine_routes.as_ref().unwrap();
        let chat = supervisor.chat_inference_for(&fixture.journal, &supervisor.turn_settings());
        let ordinary = routes.capacity();
        let mut changed = false;
        let status = chat
            .child_capacity_with_context(
                session,
                supervisor
                    .coordination
                    .policy(supervisor.coordination.settings()),
                |id| {
                    let context = routes.choices_of(id);
                    // Change the worker at the last engine read. All of these
                    // preserve the ordinary catalog and apparent availability.
                    match change {
                        Change::DedicatedWindow => routes.withdraw_for_window(),
                        Change::TurnBoundary => routes.hold_for_probe(false),
                        Change::RequestBoundary => routes.hold_for_probe(true),
                        Change::Probe => routes.withdraw_for_probe(),
                        Change::Draining => routes.drain_worker(),
                        Change::Relaunch => routes.relaunch(
                            ManagedInference::checked_row_fixture(rows),
                            ordinary.clone(),
                        ),
                        Change::ModelRemoval => routes.withdraw(MODEL),
                    }
                    changed = true;
                    context
                },
            )
            .await
            .unwrap();
        let status = serde_json::to_value(status).unwrap();
        assert!(changed, "missing parent context read for {change:?}");
        assert!(routes.is_available());
        assert!(Arc::ptr_eq(&ordinary, &routes.capacity()));
        assert_eq!(status["full_window_tokens"], rows.window);
        assert_eq!(status["default_window_tokens"], rows.window);
        assert!(status["additional_agents"]["parallel_now"].is_null());
        for field in [
            "chats_at_once",
            "running",
            "waiting",
            "full_windows_at_once",
            "parallel_children",
        ] {
            assert!(status.get(field).is_none(), "{change:?} kept {field}");
        }
    }
}

/// A measured Mac serves multiple sequences on a single instance. A
/// pressure cap changes the limits for new children at the next decision.
#[tokio::test]
async fn automatic_root_limits_follow_the_live_mac_pool() {
    use crate::{capacity::elastic::rows_check::Rows, engine::omlx::ManagedInference};
    use quip_models::{ErrorKind, ModelError};

    const MODEL: &str = "qwen4-abliterated";
    let rows = Rows::new(16, 32_768).unwrap();
    let fixture = mac_row_fixture(MODEL, rows).await;
    let supervisor = &fixture.supervisor;
    let routes = supervisor.config.engine_routes.as_ref().unwrap();
    let policy = |settings| supervisor.coordination.policy(settings);
    let catalog = || {
        let choices = supervisor.context_choices(&supervisor.turn_settings());
        let catalog = supervisor.config.chat_model_catalog(None, &choices);
        let model = &catalog.models[0];
        assert_eq!(model.context_tokens, rows.window);
        let context = model.context.as_ref().unwrap();
        assert_eq!(context.default, rows.window);
        assert!(context.reason.contains("16 simultaneous requests"));
        model.local.unwrap().pool
    };
    let limits = || {
        let policy = policy(AgentSettings::default());
        (
            policy.root_fan_out.unwrap().get(),
            policy.root_descendants.get(),
        )
    };
    assert_eq!(routes.capacity().capacity.instances, 1);
    assert_eq!(limits(), (32, 32));
    assert_eq!(catalog(), Some(PoolStatus::default()));
    for (per_agent, pinned, expected) in [(2, None, 2), (4, Some(7), 7)] {
        let policy = policy(AgentSettings {
            max_fan_out: std::num::NonZeroU16::new(per_agent).unwrap(),
            root_fan_out: pinned.and_then(std::num::NonZeroU16::new),
            ..Default::default()
        });
        assert_eq!(policy.root_fan_out.unwrap().get(), expected);
        assert_eq!(policy.max_fan_out.get(), per_agent);
    }

    let mut streams = Vec::new();
    for _ in 0..2 {
        let route = routes
            .route_model(SessionId::new(), None, false, MODEL, None)
            .await
            .unwrap();
        let gate = route.gate.as_ref().unwrap();
        let lease = gate.acquire().unwrap();
        gate.check_dispatch().await.unwrap();
        let pool = gate.pool().unwrap();
        pool.begin(4096, 4096).unwrap();
        pool.dispatched().unwrap();
        streams.push((route, lease));
    }
    assert_eq!(limits(), (32, 32), "occupied rows still count");
    let session = fixture.begin().await.session_id;
    let chat = supervisor.chat_inference_for(&fixture.journal, &supervisor.turn_settings());
    let check = || chat.child_capacity(session, || policy(AgentSettings::default()));
    let before = check().await.unwrap();
    assert_eq!(before["additional_agents"]["parallel_now"], 14);
    assert_eq!(before["additional_agents"]["including_queued"], 32);
    let mut error = ModelError::new(ErrorKind::MemoryAdmission, "out of memory");
    for (index, (route, _)) in streams.iter().enumerate() {
        let pool = route.gate.as_ref().unwrap().pool().unwrap();
        pool.end((index == 0).then_some(&mut error));
    }
    assert_eq!(error.kind, ErrorKind::PoolPressure);
    assert_eq!(catalog().unwrap().max_requests, Some(15));
    assert_eq!(limits(), (30, 30));
    let after = check().await.unwrap();
    assert_eq!(after["additional_agents"]["parallel_now"], 13);
    assert_eq!(after["additional_agents"]["including_queued"], 30);
    let load = routes.child_load(MODEL).unwrap();
    assert_eq!(load.fixed_row_window, Some(rows.window));
    assert_eq!(load.chats_at_once, 15);
    drop(streams);
    routes.stopped();
    assert!(routes.child_load(MODEL).is_none());
    assert_eq!(catalog(), None);
    assert_eq!(limits(), (4, 20));
    routes.relaunch(
        ManagedInference::checked_row_fixture(rows),
        routes.capacity(),
    );
    assert_eq!(limits(), (32, 32));
    assert_eq!(catalog(), Some(PoolStatus::default()));
    assert_eq!(routes.child_load(MODEL).unwrap().chats_at_once, 16);
    routes.withdraw(MODEL);
    assert_eq!(limits(), (4, 20));
}

impl Fixture {
    pub(super) async fn new() -> Self {
        Self::with(|_, _| {}).await
    }

    /// A fixture whose paths and configuration `configure` adjusts first.
    pub(super) async fn with(configure: impl FnOnce(&RuntimePaths, &mut ExecutionConfig)) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(
            directory.path().join("state"),
            directory.path().join("config"),
        )
        .unwrap();
        drop(StateGuard::acquire(&paths).unwrap());
        let (sender, mut receiver) = mpsc::channel::<Job>(64);
        let journal = JournalHandle::new(sender);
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
        let slots = config.inference_slots as u32;
        let supervisor = Supervisor::new(config, &paths, journal.clone(), None, false).unwrap();
        let model_admission = supervisor
            .admission
            .clone()
            .acquire_many_owned(slots)
            .await
            .unwrap();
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

    pub(super) async fn command(&self, command: Command) -> CommandResult {
        self.journal
            .execute_with_disposition(CommandRequest::new(command))
            .await
            .unwrap()
            .outcome
            .result
    }

    pub(super) async fn begin(&self) -> Run {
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
                tools: None,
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

    fn install_waiting_actor(&mut self, run: &Run) -> tokio::task::AbortHandle {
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
                turn_models: None,
                context_updates: tokio::sync::watch::Sender::new(()),
                ephemeral: None,
                goal: None,
                session_id: run.session_id,
                directory: PathBuf::new(),
                shared_writer: None,
                answering: false,
                coordinated_turn: false,
                lease,
                generation_stop: cancellation.child_token(),
                stop_after_tool: None,
                cancellation,
                task: task.id(),
                last_ceiling: None,
            },
        );
        task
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

/// A stopped ephemeral turn's in-memory results must stay consistent
/// with its separately recorded effects, even for direct StartTurn.
#[tokio::test]
async fn ephemeral_supersede_requires_a_settled_turn() {
    for (state, tool_state) in [
        (RunState::Paused, None),
        (RunState::Interrupted, None),
        (RunState::Paused, Some(ToolState::Prepared)),
        (RunState::Paused, Some(ToolState::OutcomeUnknown)),
        (RunState::Interrupted, Some(ToolState::OutcomeUnknown)),
        (RunState::Blocked, Some(ToolState::OutcomeUnknown)),
    ] {
        let mut fixture = Fixture::new().await;
        let session_id = SessionId::new();
        let branch_id = BranchId::new();
        let (chat, _) = crate::ephemeral::EphemeralChats::default()
            .open(
                CommandRequest::new(Command::CreateSession {
                    id: session_id,
                    branch_id,
                    parent_id: None,
                    cwd: fixture.directory.path().to_str().unwrap().into(),
                    name: String::new(),
                    environment: None,
                    tools: None,
                }),
                InlineEnvironment(String::new()),
                &fixture.journal,
            )
            .await
            .unwrap();
        let execute = |command| {
            chat.journal
                .execute_with_disposition(CommandRequest::new(command))
        };
        let turn = |expected_revision, supersede| Command::BeginTurn {
            id: RunId::new(),
            session_id,
            branch_id,
            expected_revision,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, "next"),
            from_queue: None,
            supersede,
        };
        let CommandResult::Run(run) = execute(turn(0, None)).await.unwrap().outcome.result else {
            panic!("expected a run");
        };
        let lease = run.lease();
        let id = ToolInvocationId::new();
        if let Some(expected) = tool_state {
            let mut message = Message::text(Role::Assistant, "Writing.");
            let arguments = serde_json::json!({"path":"target","content":"change"});
            message
                .content
                .push(ContentBlock::tool_call("one", "write", arguments.clone()));
            execute(Command::AppendNode {
                session_id,
                branch_id,
                expected_revision: 1,
                id: NodeId::new(),
                payload: NodePayload::Message(message),
                lease: Some(lease),
                consume_mail: None,
            })
            .await
            .unwrap();
            execute(Command::PrepareTool {
                lease,
                id,
                call_id: "one".into(),
                name: "write".into(),
                arguments,
                effect: EffectKind::Mutating,
            })
            .await
            .unwrap();
            if expected == ToolState::OutcomeUnknown {
                execute(Command::StartTool { lease, id }).await.unwrap();
            }
        }
        let CommandResult::Run(stopped) = execute(Command::SetRunState {
            lease,
            state,
            reason: Some("interrupted".into()),
        })
        .await
        .unwrap()
        .outcome
        .result
        else {
            panic!("expected the stopped run");
        };
        fixture
            .journal
            .call(move |store| store.fence_ephemeral_effects(run.id))
            .await
            .unwrap();
        let branch = chat
            .journal
            .call(move |store| store.get_branch(branch_id))
            .await
            .unwrap();
        let request = CommandRequest::new(turn(branch.context_revision, Some(stopped.lease())));
        let (reply, response) = oneshot::channel();
        fixture
            .supervisor
            .handle(Control {
                review_start: None,
                action: ClientAction::StartTurn(Box::new(request)),
                ephemeral: Some(chat.clone()),
                reply,
                launch: Arc::default(),
                _activity: None,
                first: None,
                mcp_review: None,
                gent_submission: None,
                caller: crate::perf_trace::daemon::Caller::current(),
            })
            .await
            .unwrap();
        let result = response.await.unwrap();
        if let Some(expected) = tool_state {
            let refusal = result.unwrap_err();
            assert_eq!(refusal.code, ErrorCode::Conflict);
            assert!(refusal.message.contains("unsettled tool"));
            assert_eq!(chat.journal.get_run(run.id).await.unwrap(), stopped);
            assert_eq!(chat.journal.get_tool(id).await.unwrap().state, expected);
            assert_eq!(
                chat.journal
                    .call(move |store| store.get_branch(branch_id))
                    .await
                    .unwrap(),
                branch
            );
            assert!(fixture.supervisor.active.is_empty());
            if expected == ToolState::OutcomeUnknown {
                assert_eq!(
                    fixture
                        .journal
                        .call(|store| store.uncertain_ephemeral_effects(None, 2))
                        .await
                        .unwrap(),
                    [(run.id, id)]
                );
            }
        } else {
            assert!(matches!(result.unwrap(), ServerResult::Command(_)));
            assert_eq!(
                chat.journal.get_run(run.id).await.unwrap().state,
                RunState::Cancelled
            );
            fixture.stop().await;
        }
    }
}

#[tokio::test]
async fn a_control_reaps_an_already_returned_actor_before_resuming() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let run = fixture.begin().await;
        let task = fixture.install_waiting_actor(&run);
        fixture.supervisor.active[&run.id].cancellation.cancel();
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        let paused = fixture.journal.get_run(run.id).await.unwrap();
        assert_eq!(paused.state, RunState::Paused);
        assert_eq!(fixture.supervisor.active[&run.id].lease, run.lease());

        // Deliberately deliver the command before polling next_completion.
        let request = CommandRequest::new(Command::ResumeRun {
            run_id: run.id,
            expected_epoch: paused.epoch,
        });
        let (reply, response) = oneshot::channel();
        fixture
            .supervisor
            .handle(Control {
                review_start: None,
                action: ClientAction::ResumeTurn(Box::new(request)),
                ephemeral: None,
                reply,
                launch: Arc::default(),
                _activity: None,
                first: None,
                mcp_review: None,
                gent_submission: None,
                caller: crate::perf_trace::daemon::Caller::current(),
            })
            .await
            .unwrap();
        let ServerResult::Command(receipt) = response.await.unwrap().unwrap() else {
            panic!("expected a resume receipt");
        };
        let CommandResult::Run(resumed) = receipt.result else {
            panic!("expected the resumed run");
        };
        assert!(resumed.epoch > paused.epoch);
        assert_eq!(fixture.supervisor.active[&run.id].lease, resumed.lease());
        fixture.stop().await;
    })
    .await
    .expect("a ready actor must not block the next control");
}

#[tokio::test]
async fn a_new_run_id_waits_for_the_completed_actor_even_with_spare_slots() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let run = fixture.begin().await;
        let lease = run.lease();
        let task = fixture.install_waiting_actor(&run);
        assert!(!fixture.supervisor.at_active_work_limit());
        fixture
            .command(Command::SetRunState {
                lease,
                state: RunState::Completed,
                reason: None,
            })
            .await;
        let request = CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id: run.session_id,
            branch_id: run.branch_id,
            expected_revision: 0,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, "next"),
            from_queue: None,
            supersede: None,
        });
        let error = fixture
            .supervisor
            .start(
                request.clone(),
                TurnStart::Prompt(None, None),
                None,
                Default::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Busy);
        assert_eq!(error.message, EXECUTOR_FINISHING);
        let lookup = request.clone();
        assert!(
            fixture
                .journal
                .call(move |store| store.replay_command(&lookup))
                .await
                .unwrap()
                .is_none()
        );
        // The test actor has no more journal work after completion.
        task.abort();
        let completion = fixture.supervisor.next_completion().await.unwrap();
        fixture.supervisor.finished(completion).await.unwrap();
        let ServerResult::Command(receipt) = fixture
            .supervisor
            .start(
                request,
                TurnStart::Prompt(None, None),
                None,
                Default::default(),
            )
            .await
            .unwrap()
        else {
            panic!("expected a new turn");
        };
        assert!(matches!(receipt.result, CommandResult::Run(ref next) if next.id != run.id));
        fixture.stop().await;
    })
    .await
    .expect("the old actor should release the chat");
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
                turn_models: None,
                context_updates: tokio::sync::watch::Sender::new(()),
                ephemeral: None,
                goal: None,
                session_id: run.session_id,
                directory: PathBuf::new(),
                shared_writer: None,
                answering: false,
                coordinated_turn: false,
                lease,
                cancellation: Cancellation::new(),
                generation_stop: Cancellation::new(),
                stop_after_tool: None,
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
            .start(request.clone(), TurnStart::Resume, None, Default::default())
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

        let ServerResult::Command(receipt) = fixture
            .supervisor
            .start(request, TurnStart::Resume, None, Default::default())
            .await
            .unwrap()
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
                turn_models: None,
                context_updates: tokio::sync::watch::Sender::new(()),
                ephemeral: None,
                goal: None,
                session_id: run.session_id,
                directory: PathBuf::new(),
                shared_writer: None,
                answering: false,
                coordinated_turn: false,
                lease,
                cancellation: Cancellation::new(),
                generation_stop: Cancellation::new(),
                stop_after_tool: None,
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
                turn_models: None,
                context_updates: tokio::sync::watch::Sender::new(()),
                ephemeral: None,
                goal: None,
                session_id: run.session_id,
                directory: PathBuf::new(),
                shared_writer: None,
                answering: false,
                coordinated_turn: false,
                lease,
                generation_stop: cancellation.child_token(),
                stop_after_tool: None,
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
            false,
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
            false,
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

/// A capacity status names the chats a probe would affect from the
/// journal, on a task of its own: while the journal is busy the daemon's
/// loop has moved on, so it keeps polling a running probe and its
/// watchdog, and the client gets its answer once the journal reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_capacity_status_waits_for_the_journal_off_the_daemon_loop() {
    let fixture = Fixture::new().await;
    let (started, running) = std::sync::mpsc::channel::<()>();
    let (release, held) = std::sync::mpsc::channel::<()>();
    let journal = fixture.journal.clone();
    let busy = tokio::spawn(async move {
        journal
            .call(move |_| {
                let _ = started.send(());
                let _ = held.recv();
                Ok(())
            })
            .await
    });
    tokio::task::spawn_blocking(move || running.recv().unwrap())
        .await
        .unwrap();

    let (reply, mut answer) = oneshot::channel();
    let status = CapacityStatus {
        backend: EngineBackend::Omlx,
        probe_model: None,
        current: None,
        run: None,
        work: None,
        other_health: Default::default(),
        health: None,
        auto_probe: Default::default(),
    };
    fixture
        .supervisor
        .answer_capacity_status(status.clone(), reply);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(matches!(
        answer.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));

    release.send(()).unwrap();
    busy.await.unwrap().unwrap();
    let answered = timeout(Duration::from_secs(5), answer)
        .await
        .unwrap()
        .unwrap();
    let Ok(ServerResult::Capacity(answered)) = answered else {
        panic!("expected a capacity status, got {answered:?}");
    };
    assert_eq!(
        *answered,
        CapacityStatus {
            work: Some(CapacityWork::default()),
            ..status
        }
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
    let trust = crate::trust::TrustContext {
        extensions: Default::default(),
        session_id: session,
        cwd: cwd.clone(),
        environment: environment.to_vec(),
        ephemeral: None,
    };
    let mcp = fixture
        .supervisor
        .mcp
        .for_turn(session, lease, &environment, false, trust);
    let extensions = fixture.supervisor.extensions.for_turn(
        Default::default(),
        session,
        lease,
        &cwd,
        &environment,
        None,
    );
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
            connection_scope: Default::default(),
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
                tools: None,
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

/// A child the user spawned for `run`'s session, for coordination tests.
pub(super) async fn coordinated_child(fixture: &Fixture, run: &Run) -> AgentId {
    child_with_workspace(
        fixture,
        run,
        AgentPermissions {
            files: AgentFileAccess::Read,
            shell: false,
            browser: false,
            spawn: false,
        },
        AgentWorkspace::Research,
    )
    .await
}

pub(super) async fn child_with_workspace(
    fixture: &Fixture,
    run: &Run,
    permissions: AgentPermissions,
    workspace: AgentWorkspace,
) -> AgentId {
    let parent = run.session_id;
    let blobs = fixture.supervisor.blobs.clone();
    let execution = fixture
        .journal
        .call(move |store| {
            store.execute_agent(
                &AgentRequest {
                    id: CommandId::new(),
                    command: AgentCommand::Spawn(Box::new(SpawnAgent {
                        context: None,
                        effort: None,
                        reason: None,
                        id: SessionId::new(),
                        parent_id: parent,
                        branch_id: BranchId::new(),
                        parent_goal: None,
                        name: "Reader".into(),
                        objective: "Read the fixture.".into(),
                        model: None,
                        permissions,
                        workspace,
                    })),
                },
                quip_store::AgentActor::User,
                &quip_store::AgentPolicy::new("supervisor-test".into()),
                &blobs,
                crate::now_ms(),
            )
        })
        .await
        .unwrap();
    let AgentCommandResult::Agent(child) = execution.outcome.result else {
        panic!("expected an agent receipt");
    };
    child.id
}

/// Start an `agent_wait` invocation as the executor journals it.
async fn started_wait(fixture: &Fixture, lease: RunLease, wait: AgentWait) -> ToolInvocationId {
    let id = ToolInvocationId::new();
    fixture
        .command(Command::PrepareTool {
            lease,
            id,
            call_id: id.to_string(),
            name: "agent_wait".into(),
            arguments: serde_json::to_value(wait).unwrap(),
            effect: EffectKind::Mutating,
        })
        .await;
    fixture.command(Command::StartTool { lease, id }).await;
    id
}

/// Every coordination call the store refuses reaches the model as a refusal.
/// Only a worktree spawn and Git workspace changes may report an unknown
/// outcome, and those are not exercised here. agent_list reads only its own
/// children, which model input cannot make the store refuse.
#[tokio::test]
async fn refused_coordination_calls_are_refusals_not_unknown_outcomes() {
    use quip_agent::executor::{
        AgentFollowUpArgs, AgentInterruptArgs, AgentTargetArgs, CoordinatedCall,
    };
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let run = fixture.begin().await;
        let lease = run.lease();
        let session = fixture.journal.get_session(run.session_id).await.unwrap();
        let prepared = fixture.supervisor.prepare_execution(session).unwrap();
        let tools = fixture
            .supervisor
            .agent_tools(run.session_id, &prepared.tool_context);
        let stranger = SessionId::new();
        let unknown_child = AgentWait::Child {
            agent_id: stranger,
            timeout_seconds: None,
        };
        let unknown_question = AgentWait::Answer {
            correlation_id: MailId::new(),
            timeout_seconds: None,
        };
        let calls = vec![
            (
                "send",
                ToolInvocationId::new(),
                CoordinatedCall::Send(AgentSendArgs {
                    recipient: Some(stranger),
                    kind: MailKind::Update,
                    body: "Hello.".into(),
                    reply_to: None,
                    attachments: Vec::new(),
                }),
            ),
            (
                "follow-up",
                ToolInvocationId::new(),
                CoordinatedCall::FollowUp(AgentFollowUpArgs {
                    agent_id: stranger,
                    objective: Some("Read it again.".into()),
                    question: None,
                }),
            ),
            (
                "interrupt",
                ToolInvocationId::new(),
                CoordinatedCall::Interrupt(AgentInterruptArgs {
                    agent_id: stranger,
                    mode: AgentInterruptMode::Pause,
                    reason: Some("Wait for the schema.".into()),
                }),
            ),
            (
                "result",
                ToolInvocationId::new(),
                CoordinatedCall::Result(AgentTargetArgs {
                    source: None,
                    agent_id: stranger,
                    offset: 0,
                    latest_answer: false,
                }),
            ),
            (
                "child wait",
                started_wait(&fixture, lease, unknown_child).await,
                CoordinatedCall::Wait(unknown_child),
            ),
            (
                "answer wait",
                started_wait(&fixture, lease, unknown_question).await,
                CoordinatedCall::Wait(unknown_question),
            ),
            (
                "research spawn",
                ToolInvocationId::new(),
                CoordinatedCall::Spawn(AgentSpawnArgs {
                    inherit_memory: false,
                    context: None,
                    effort: None,
                    reason: None,
                    name: None,
                    objective: String::new(),
                    model: None,
                    workspace: Some(AgentWorkspaceChoice::Research),
                    permissions: None,
                }),
            ),
        ];
        let live = Cancellation::new();
        for (name, invocation, call) in calls {
            match tools.call(lease, invocation, call, &live).await {
                Err(ToolError::Refused(text)) => {
                    assert!(text.starts_with("Not "), "{name}: {text}");
                }
                Err(error) => panic!("{name} was not refused: {error:?}"),
                Ok(_) => panic!("{name} succeeded"),
            }
        }
        fixture.stop().await;
    })
    .await
    .expect("coordination refusals must not hang");
}

/// Reading and pausing share one check that the target is a direct child, so
/// its refusal must suit both.
#[tokio::test]
async fn reading_or_pausing_an_agent_that_is_not_a_direct_child_is_refused() {
    use quip_agent::executor::{AgentInterruptArgs, AgentTargetArgs, CoordinatedCall};
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let run = fixture.begin().await;
        let child = coordinated_child(&fixture, &run).await;
        let session = fixture.journal.get_session(run.session_id).await.unwrap();
        let prepared = fixture.supervisor.prepare_execution(session).unwrap();
        // The child asks about itself: its parent is the root, not the child.
        let tools = fixture
            .supervisor
            .agent_tools(child, &prepared.tool_context);
        let live = Cancellation::new();
        for (verb, call) in [
            (
                "Not read",
                CoordinatedCall::Result(AgentTargetArgs {
                    source: None,
                    agent_id: child,
                    offset: 0,
                    latest_answer: false,
                }),
            ),
            (
                "Not paused",
                CoordinatedCall::Interrupt(AgentInterruptArgs {
                    agent_id: child,
                    mode: AgentInterruptMode::Pause,
                    reason: None,
                }),
            ),
            (
                "Not closed",
                CoordinatedCall::Interrupt(AgentInterruptArgs {
                    agent_id: child,
                    mode: AgentInterruptMode::Close,
                    reason: None,
                }),
            ),
        ] {
            let Err(ToolError::Refused(text)) = tools
                .call(run.lease(), ToolInvocationId::new(), call, &live)
                .await
            else {
                panic!("{verb}: expected a refusal");
            };
            assert_eq!(
                text,
                format!(
                    "{verb}: agent {child} is not your direct child; \
                     you can only act on agents you started. Nothing was changed."
                )
            );
        }
        let record = fixture
            .journal
            .call(move |store| store.get_agent(child))
            .await
            .unwrap();
        assert_ne!(record.state, AgentState::Paused);
        assert_ne!(record.state, AgentState::Cancelled);
        fixture.stop().await;
    })
    .await
    .expect("direct-child refusals must not hang");
}

/// A child learns that mail arrives by itself and how to report.
#[tokio::test]
async fn child_instruction_says_mail_arrives_by_itself() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let run = fixture.begin().await;
        let child = coordinated_child(&fixture, &run).await;
        let record = fixture
            .journal
            .call(move |store| store.get_agent(child))
            .await
            .unwrap();
        assert!(agents::child_instruction(&record).contains(
            "Do this assignment yourself by default. Avoid delegating small steps or adding optional work. Parent messages arrive automatically. Never poll. After asking a question, you do not need agent_wait. End your turn and Quip wakes you with the answer. When done, finish with your final message or send agent_send kind result alone. Use kind answer for a question during work. Do not repeat an answer or send acknowledgements."
        ));
        fixture.stop().await;
    })
    .await
    .expect("the instruction must not hang");
}

/// agent_mail_read returns whole messages the session sent or received and
/// refuses any other, through the daemon's own handler.
#[tokio::test]
async fn agent_mail_read_returns_whole_messages_the_session_may_read() {
    use quip_agent::executor::{AgentMailReadArgs, CoordinatedCall};
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let run = fixture.begin().await;
        let lease = run.lease();
        let child = coordinated_child(&fixture, &run).await;
        let session = fixture.journal.get_session(run.session_id).await.unwrap();
        let prepared = fixture.supervisor.prepare_execution(session).unwrap();
        let tools = fixture
            .supervisor
            .agent_tools(run.session_id, &prepared.tool_context);
        let live = Cancellation::new();
        let body = format!("{}The end of the objective.", "Use fixture A. ".repeat(300));
        let invocation = ToolInvocationId::new();
        tools
            .call(
                lease,
                invocation,
                CoordinatedCall::Send(AgentSendArgs {
                    recipient: Some(child),
                    kind: MailKind::Update,
                    body: body.clone(),
                    reply_to: None,
                    attachments: Vec::new(),
                }),
                &live,
            )
            .await
            .unwrap();
        let sent = MailId(invocation.0);
        let read = tools
            .call(
                lease,
                ToolInvocationId::new(),
                CoordinatedCall::MailRead(AgentMailReadArgs { mail: vec![sent] }),
                &live,
            )
            .await
            .unwrap();
        let text = read
            .result
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(text.contains(&format!(
            "update {sent} from you to {child}, sent by an agent"
        )));
        assert!(text.contains("The end of the objective."));
        assert_eq!(read.result.structured_content["mail"][0], sent.to_string());
        let stranger = MailId::new();
        match tools
            .call(
                lease,
                ToolInvocationId::new(),
                CoordinatedCall::MailRead(AgentMailReadArgs {
                    mail: vec![sent, stranger],
                }),
                &live,
            )
            .await
        {
            Err(ToolError::Refused(text)) => assert_eq!(
                text,
                format!(
                    "Not read: {} is not a message you sent or received. Nothing was read.",
                    &stranger.to_string()[28..]
                )
            ),
            other => panic!("expected a refusal, got {other:?}"),
        }
        fixture.stop().await;
    })
    .await
    .expect("reading mail must not hang");
}

/// A call that a stopped turn has not run yet is refused as not run, whether
/// the turn stopped before dispatch or while a spawn waited for its turn.
#[tokio::test]
async fn coordination_calls_stopped_before_they_run_are_not_run() {
    use quip_agent::executor::{CoordinatedCall, NOT_RUN};
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let run = fixture.begin().await;
        let lease = run.lease();
        let child = coordinated_child(&fixture, &run).await;
        let session = fixture.journal.get_session(run.session_id).await.unwrap();
        let prepared = fixture.supervisor.prepare_execution(session).unwrap();
        let tools = fixture
            .supervisor
            .agent_tools(run.session_id, &prepared.tool_context);

        let stopped = Cancellation::new();
        stopped.cancel();
        let send = CoordinatedCall::Send(AgentSendArgs {
            recipient: Some(child),
            kind: MailKind::Update,
            body: "Use fixture A.".into(),
            reply_to: None,
            attachments: Vec::new(),
        });
        match tools
            .call(lease, ToolInvocationId::new(), send, &stopped)
            .await
        {
            Err(ToolError::Refused(text)) => assert_eq!(text, NOT_RUN),
            other => panic!("expected a not-run refusal, got {other:?}"),
        }
        let accepted = fixture
            .journal
            .call(move |store| store.mailbox_cursor(child))
            .await
            .unwrap()
            .accepted;
        assert_eq!(accepted, 0);

        // Another spawn holds the lock; this one stops while it waits.
        let held = fixture.supervisor.coordination.hold_spawn_lock().await;
        let stopping = Cancellation::new();
        let spawn = CoordinatedCall::Spawn(AgentSpawnArgs {
            inherit_memory: false,
            context: None,
            effort: None,
            reason: None,
            name: None,
            objective: "Read the other fixture.".into(),
            model: None,
            workspace: Some(AgentWorkspaceChoice::Research),
            permissions: None,
        });
        let call = tools.call(lease, ToolInvocationId::new(), spawn, &stopping);
        tokio::pin!(call);
        assert!(
            timeout(Duration::from_millis(50), &mut call).await.is_err(),
            "the spawn must wait for the lock"
        );
        stopping.cancel();
        match call.await {
            Err(ToolError::Refused(text)) => assert_eq!(text, NOT_RUN),
            other => panic!("expected a not-run refusal, got {other:?}"),
        }
        drop(held);
        let parent = run.session_id;
        let children = fixture
            .journal
            .call(move |store| store.list_agents(parent, None, 10))
            .await
            .unwrap();
        assert_eq!(children.len(), 1);
        fixture.stop().await;
    })
    .await
    .expect("stopped coordination calls must not hang");
}

#[tokio::test]
async fn a_reattached_job_that_left_its_group_holds_the_workspace_until_exit() {
    use quip_store::{JobLimits, NewJob};
    use quip_tools::process::{Liveness, identity, liveness};
    use std::{io::Write, os::unix::process::CommandExt, process::Stdio};

    let fixture = Fixture::with(|_, config| config.jobs.poll = Duration::from_millis(20)).await;
    let run = fixture.begin().await;
    let lease = run.lease();
    let tool_id = ToolInvocationId::new();
    fixture
        .command(Command::PrepareTool {
            lease,
            id: tool_id,
            call_id: tool_id.to_string(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "fixture"}),
            effect: EffectKind::Unknown,
        })
        .await;
    fixture
        .command(Command::StartTool { lease, id: tool_id })
        .await;
    // Both children exit on stdin EOF, including on a failed assertion.
    let mut leader = std::process::Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let root = fixture.directory.path();
    let mut worker = std::process::Command::new("python3")
        .args([
            "-I",
            "-S",
            "-c",
            "import os; os.read(0,1); os.setsid(); open('moved','w').close(); os.read(0,1)",
        ])
        .current_dir(root)
        .stdin(Stdio::piped())
        .process_group(leader.id() as i32)
        .spawn()
        .unwrap();
    let mut process = identity(worker.id()).unwrap().unwrap();
    process.process_group = Some(leader.id());
    let now = crate::now_ms();
    let id = JobId::new();
    let job = NewJob {
        id,
        session_id: run.session_id,
        run_id: run.id,
        tool_id,
        command: "fixture".into(),
        process: process.clone(),
        started_at: now,
        timeout_at: now + 60_000,
    };
    assert!(
        fixture
            .journal
            .call(move |store| store.record_job(&job, JobLimits::default(), now))
            .await
            .unwrap()
    );
    worker.stdin.as_mut().unwrap().write_all(b"x").unwrap();
    timeout(Duration::from_secs(5), async {
        while !root.join("moved").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let jobs = &fixture.supervisor.jobs;
    jobs.recover().await.unwrap();
    let other = SessionId::new();
    assert!(jobs.occupies(other, root, |_| true));
    let result = timeout(Duration::from_secs(5), jobs.kill_by_user(id))
        .await
        .unwrap();
    assert!(result.unwrap_err().to_string().contains("still running"));
    assert_eq!(liveness(&process), Liveness::Running);
    assert!(leader.try_wait().unwrap().is_none());
    assert!(jobs.occupies(other, root, |_| true));
    drop(worker.stdin.take());
    assert!(worker.wait().unwrap().success());
    timeout(Duration::from_secs(5), async {
        while jobs.occupies(other, root, |_| true) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let ended = fixture
        .journal
        .call(move |store| store.get_job(id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ended.state, JobState::Exited);
    assert!(leader.wait().unwrap().success());
    jobs.shutdown().await;
}
