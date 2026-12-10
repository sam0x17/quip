use super::*;
use std::{fs::Permissions, os::unix::fs::PermissionsExt};

struct Fixture {
    _directory: tempfile::TempDir,
    store: Store,
    blobs: BlobStore,
    session: SessionId,
    goal: GoalId,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let mut store = Store::in_memory().unwrap();
        let blobs = BlobStore::open(directory.path().join("blobs")).unwrap();
        let (session, goal) = create_goal(&mut store, &blobs, directory.path());
        Self {
            _directory: directory,
            store,
            blobs,
            session,
            goal,
        }
    }

    /// Another chat with a goal of its own, in the same journal.
    fn add_goal(&mut self) -> (SessionId, GoalId) {
        create_goal(&mut self.store, &self.blobs, self._directory.path())
    }

    fn view(&self) -> GoalView {
        get_goal(&self.store, &self.blobs, self.session, Some(self.goal))
            .unwrap()
            .unwrap()
    }

    fn claim(&mut self) -> Run {
        let record = self.store.get_goal(self.goal).unwrap();
        claim(&mut self.store, &self.blobs, &record)
            .unwrap()
            .unwrap()
            .0
    }

    fn revoke(&mut self, engine_restored: bool) -> Run {
        let run = self.claim();
        self.store
            .execute(
                &CommandRequest::new(Command::SetRunState {
                    lease: run.lease(),
                    state: RunState::Blocked,
                    reason: Some(ENGINE_DISABLED_RUN_REASON.into()),
                }),
                crate::now_ms(),
            )
            .unwrap();
        settle(
            &mut self.store,
            &self.blobs,
            self.goal,
            run.lease(),
            engine_restored,
        )
        .unwrap();
        run
    }

    fn control(&mut self, command: GoalUserCommand, engine_available: bool) {
        control::apply(
            &mut self.store,
            &self.blobs,
            &GoalRequest {
                id: CommandId::new(),
                session_id: self.session,
                command,
            },
            engine_available,
        )
        .unwrap();
    }
}

/// A new chat in `cwd` and a running goal in it.
fn create_goal(store: &mut Store, blobs: &BlobStore, cwd: &std::path::Path) -> (SessionId, GoalId) {
    let session = SessionId::new();
    store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: session,
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: cwd.to_str().unwrap().into(),
                name: "Engine test".into(),
                environment: None,
            }),
            1,
        )
        .unwrap();
    let id = CommandId::new();
    control::apply(
        store,
        blobs,
        &GoalRequest {
            id,
            session_id: session,
            command: GoalUserCommand::Create {
                spec: GoalSpec {
                    objective: "Verify goal recovery.".into(),
                    criteria: Vec::new(),
                },
            },
        },
        true,
    )
    .unwrap();
    (session, GoalId(id.0))
}

fn target(view: &GoalView) -> GoalTarget {
    GoalTarget {
        id: view.record.id,
        revision: view.record.revision,
    }
}

#[test]
fn starting_the_engine_preserves_an_explicitly_paused_goal() {
    let mut fixture = Fixture::new();
    let run = fixture.revoke(false);
    let waiting = fixture.view();
    assert_eq!(waiting.record.checkpoint.status, GoalStatusKind::Waiting);
    assert_eq!(waiting.reason.as_deref(), Some(ENGINE_DISABLED_RUN_REASON));
    assert_eq!(waiting.work_items[0].consecutive_unchanged, 0);
    assert_eq!(fixture.store.next_goal_wake().unwrap(), None);
    fixture.control(
        GoalUserCommand::Pause {
            target: target(&waiting),
        },
        false,
    );

    let paused = fixture.view();
    wake_engine_goal(&mut fixture.store, &fixture.blobs, &paused.record).unwrap();
    let paused = fixture.view();
    assert_eq!(paused.record.checkpoint.status, GoalStatusKind::Paused);
    assert_eq!(fixture.store.next_goal_wake().unwrap(), None);

    fixture.control(
        GoalUserCommand::Resume {
            target: target(&paused),
            retry_item: None,
        },
        true,
    );
    let resumed = fixture.claim();
    assert_eq!(resumed.id, run.id);
    assert!(resumed.epoch > run.epoch);
}

#[test]
fn engine_restart_before_settlement_keeps_the_goal_eligible() {
    let mut fixture = Fixture::new();
    let run = fixture.revoke(true);
    let view = fixture.view();
    assert_eq!(view.record.checkpoint.status, GoalStatusKind::Running);
    assert_eq!(view.work_items[0].consecutive_unchanged, 0);
    assert_eq!(fixture.claim().id, run.id);
}

fn archive_request(store: &Store, session: SessionId) -> CommandRequest {
    CommandRequest::new(Command::ArchiveSession {
        session_id: session,
        expected_revision: store.get_session(session).unwrap().metadata_revision,
    })
}

#[test]
fn deleting_a_chat_cancels_its_active_and_queued_goals() {
    let mut fixture = Fixture::new();
    fixture.control(
        GoalUserCommand::Queue {
            spec: GoalSpec {
                objective: "Run after the first goal.".into(),
                criteria: Vec::new(),
            },
        },
        true,
    );
    let queued = fixture
        .store
        .next_queued_goal(fixture.session)
        .unwrap()
        .unwrap();
    assert!(fixture.store.next_goal_wake().unwrap().is_some());

    let request = archive_request(&fixture.store, fixture.session);
    let outcome = archive_session(&mut fixture.store, &fixture.blobs, &request).unwrap();
    let CommandResult::Session(session) = &outcome.result else {
        panic!("expected the archived chat");
    };
    assert!(session.archived);
    for id in [fixture.goal, queued.id] {
        let record = fixture.store.get_goal(id).unwrap();
        assert_eq!(record.slot, GoalSlot::History);
        assert_eq!(record.checkpoint.status, GoalStatusKind::Cancelled);
    }
    assert!(
        fixture
            .store
            .active_goal(fixture.session)
            .unwrap()
            .is_none()
    );
    assert_eq!(fixture.store.next_goal_wake().unwrap(), None);
    assert!(
        !fixture
            .store
            .family_has_unfinished_goals(fixture.session)
            .unwrap()
    );
    // A retry with the same command ID replays the receipt.
    assert_eq!(
        archive_session(&mut fixture.store, &fixture.blobs, &request).unwrap(),
        outcome
    );
}

#[test]
fn deleting_a_chat_waits_for_its_goal_attempt_then_cancels_the_idle_run() {
    let mut fixture = Fixture::new();
    let run = fixture.claim();
    let request = archive_request(&fixture.store, fixture.session);
    assert!(matches!(
        archive_session(&mut fixture.store, &fixture.blobs, &request),
        Err(StoreError::Busy(_))
    ));
    assert!(!fixture.store.get_session(fixture.session).unwrap().archived);
    assert!(
        fixture
            .store
            .active_goal(fixture.session)
            .unwrap()
            .is_some()
    );

    fixture
        .store
        .execute(
            &CommandRequest::new(Command::SetRunState {
                lease: run.lease(),
                state: RunState::Blocked,
                reason: Some(ENGINE_DISABLED_RUN_REASON.into()),
            }),
            crate::now_ms(),
        )
        .unwrap();
    settle(
        &mut fixture.store,
        &fixture.blobs,
        fixture.goal,
        run.lease(),
        false,
    )
    .unwrap();
    archive_session(&mut fixture.store, &fixture.blobs, &request).unwrap();
    let run = fixture.store.get_run(run.id).unwrap();
    assert_eq!(run.state, RunState::Cancelled);
    assert_eq!(run.reason.as_deref(), Some("chat deleted"));
    assert_eq!(
        fixture
            .store
            .get_goal(fixture.goal)
            .unwrap()
            .checkpoint
            .status,
        GoalStatusKind::Cancelled
    );
}

/// Blocks the goal's next work item on a dependency, as admission does when
/// its chat cannot run.
fn block(store: &mut Store, blobs: &BlobStore, id: GoalId) {
    let record = store.get_goal(id).unwrap();
    let mut goal = read_goal(blobs, &record).unwrap();
    let now = crate::now_ms();
    let item = goal.next_runnable(now).unwrap();
    let progress = goal.work()[&item].progress.clone();
    store
        .execute_goal_operation(
            blobs,
            CommandId::new(),
            &(id, record.revision, "test_block"),
            now,
            |tx| {
                mutate(
                    tx,
                    blobs,
                    &record,
                    &mut goal,
                    Authority::Controller,
                    GoalCommand::Observe {
                        item,
                        progress,
                        availability: WorkAvailability::Blocked {
                            reason: dependency("The chat's directory is missing.".into()),
                        },
                    },
                    now,
                )?;
                Ok(())
            },
        )
        .unwrap();
}

/// Runs the startup pass over every page of active goals, as recovery does
/// when `goals.resume_after_restart` is false, and returns how many it paused.
fn pause_all_after_restart(store: &mut Store, blobs: &BlobStore) -> u64 {
    let mut paused = 0;
    let mut cursor = None;
    loop {
        let (count, next) = pause_page_after_restart(store, blobs, cursor).unwrap();
        paused += count;
        cursor = next;
        if cursor.is_none() {
            break paused;
        }
    }
}

#[test]
fn a_restart_pass_pauses_each_runnable_goal_once_and_resumes_after_a_crash() {
    let mut fixture = Fixture::new();
    let running = fixture.goal;

    // A goal that waits for the engine.
    let (waiting_session, waiting) = fixture.add_goal();
    let record = fixture.store.get_goal(waiting).unwrap();
    let (run, ..) = claim(&mut fixture.store, &fixture.blobs, &record)
        .unwrap()
        .unwrap();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::SetRunState {
                lease: run.lease(),
                state: RunState::Blocked,
                reason: Some(ENGINE_DISABLED_RUN_REASON.into()),
            }),
            crate::now_ms(),
        )
        .unwrap();
    settle(
        &mut fixture.store,
        &fixture.blobs,
        waiting,
        run.lease(),
        false,
    )
    .unwrap();

    // A goal the user paused keeps its reason and its revision.
    let (held_session, held) = fixture.add_goal();
    let view = get_goal(&fixture.store, &fixture.blobs, held_session, Some(held))
        .unwrap()
        .unwrap();
    control::apply(
        &mut fixture.store,
        &fixture.blobs,
        &GoalRequest {
            id: CommandId::new(),
            session_id: held_session,
            command: GoalUserCommand::Pause {
                target: target(&view),
            },
        },
        true,
    )
    .unwrap();
    let held_before = fixture.store.get_goal(held).unwrap();

    // A blocked goal keeps its block, which needs the user or a recheck
    // rather than a pause.
    let (blocked_session, blocked) = fixture.add_goal();
    block(&mut fixture.store, &fixture.blobs, blocked);
    let blocked_before = fixture.store.get_goal(blocked).unwrap();

    let (last_session, last) = fixture.add_goal();
    let status = |fixture: &Fixture, session, goal| {
        let view = get_goal(&fixture.store, &fixture.blobs, session, Some(goal))
            .unwrap()
            .unwrap();
        (view.record.checkpoint.status, view.reason)
    };
    let blocked_status = status(&fixture, blocked_session, blocked);
    assert_eq!(blocked_status.0, GoalStatusKind::Blocked);
    assert_eq!(
        status(&fixture, waiting_session, waiting).0,
        GoalStatusKind::Waiting
    );
    assert_eq!(
        status(&fixture, fixture.session, running).0,
        GoalStatusKind::Running
    );

    // The daemon stops after pausing the first goal.
    let first = fixture.store.get_goal(running).unwrap();
    assert!(pause_after_restart(&mut fixture.store, &fixture.blobs, &first).unwrap());
    let paused_first = fixture.store.get_goal(running).unwrap();

    // The next start pauses the rest and leaves the paused goals alone.
    assert_eq!(
        pause_all_after_restart(&mut fixture.store, &fixture.blobs),
        2
    );
    assert_eq!(fixture.store.get_goal(running).unwrap(), paused_first);
    assert_eq!(fixture.store.get_goal(held).unwrap(), held_before);
    assert_eq!(fixture.store.get_goal(blocked).unwrap(), blocked_before);
    assert_eq!(status(&fixture, blocked_session, blocked), blocked_status);
    let stopped = (GoalStatusKind::Paused, Some("RuntimeStopped".to_owned()));
    assert_eq!(status(&fixture, fixture.session, running), stopped);
    assert_eq!(status(&fixture, waiting_session, waiting), stopped);
    assert_eq!(status(&fixture, last_session, last), stopped);
    assert_eq!(
        status(&fixture, held_session, held),
        (GoalStatusKind::Paused, Some("UserRequested".to_owned()))
    );

    // Startup then releases the work that waited for the engine. That
    // leaves every goal paused or blocked, with nothing for the scheduler,
    // and a third start changes nothing.
    for id in [running, waiting, last, held, blocked] {
        let record = fixture.store.get_goal(id).unwrap();
        wake_engine_goal(&mut fixture.store, &fixture.blobs, &record).unwrap();
    }
    assert_eq!(status(&fixture, waiting_session, waiting), stopped);
    assert_eq!(fixture.store.get_goal(blocked).unwrap(), blocked_before);
    assert_eq!(fixture.store.next_goal_wake().unwrap(), None);
    assert!(
        fixture
            .store
            .ready_goals(crate::now_ms() + 60_000, None, 8)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        pause_all_after_restart(&mut fixture.store, &fixture.blobs),
        0
    );

    // The user resumes a goal explicitly, and it continues its turn without
    // waiting for the engine again.
    let view = get_goal(
        &fixture.store,
        &fixture.blobs,
        waiting_session,
        Some(waiting),
    )
    .unwrap()
    .unwrap();
    control::apply(
        &mut fixture.store,
        &fixture.blobs,
        &GoalRequest {
            id: CommandId::new(),
            session_id: waiting_session,
            command: GoalUserCommand::Resume {
                target: target(&view),
                retry_item: None,
            },
        },
        true,
    )
    .unwrap();
    let record = fixture.store.get_goal(waiting).unwrap();
    assert_eq!(record.checkpoint.status, GoalStatusKind::Running);
    let (resumed, ..) = claim(&mut fixture.store, &fixture.blobs, &record)
        .unwrap()
        .unwrap();
    assert_eq!(resumed.id, run.id);
}

/// A daemon's supervisor over `journal`. `engine_down` leaves its managed
/// engine unpublished; `settings` are the saved settings it started from.
fn supervisor(
    paths: &RuntimePaths,
    journal: &JournalHandle,
    engine_down: bool,
    settings: Option<crate::settings::Settings>,
) -> Supervisor {
    let mut config = ExecutionConfig::qwen(
        "http://127.0.0.1:9/v1/chat/completions",
        "goal-recovery-test",
        std::env::current_exe().unwrap(),
        8192,
        1024,
    )
    .unwrap();
    config.skill_settings.enabled = false;
    if engine_down {
        config.engine_routes = Some(Arc::default());
    }
    let live = settings.map(|settings| {
        let store = crate::settings::SettingsStore::open(&paths.config).unwrap();
        Arc::new(crate::settings::LiveSettings::new(
            crate::settings::SettingsBaseline::new(store, None, settings),
        ))
    });
    Supervisor::new(config, paths, journal.clone(), live).unwrap()
}

/// Startup recovery pauses a goal that waited for the engine and then still
/// releases its engine wait, so once the user resumes it the scheduler can
/// claim it at once, with no engine transition in between.
#[tokio::test]
async fn recovery_releases_the_engine_wait_of_a_goal_it_paused() {
    let directory = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let paths = RuntimePaths::new(
        directory.path().join("state"),
        directory.path().join("config"),
    )
    .unwrap();
    drop(crate::StateGuard::acquire(&paths).unwrap());
    let (sender, mut receiver) = mpsc::channel::<crate::journal::Job>(64);
    let journal = JournalHandle(sender, None);
    let mut store = Store::in_memory().unwrap();
    let worker = tokio::spawn(async move {
        while let Some(job) = receiver.recv().await {
            job(&mut store);
        }
    });

    // The first daemon's engine is down, so its scheduler parks the goal
    // until the engine starts.
    let mut first = supervisor(&paths, &journal, true, None);
    let session = SessionId::new();
    let cwd = directory.path().to_str().unwrap().to_owned();
    journal
        .call(move |store| {
            store.execute(
                &CommandRequest::new(Command::CreateSession {
                    id: session,
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd,
                    name: "Goal recovery test".into(),
                    environment: None,
                }),
                crate::now_ms(),
            )
        })
        .await
        .unwrap();
    let create = GoalRequest {
        id: CommandId::new(),
        session_id: session,
        command: GoalUserCommand::Create {
            spec: GoalSpec {
                objective: "Verify goal recovery.".into(),
                criteria: Vec::new(),
            },
        },
    };
    first.control_goal(create.clone()).await.unwrap();
    let goal = GoalId(create.id.0);
    first.schedule_goals().await.unwrap();
    let blobs = first.blobs.clone();
    let view = move |journal: &JournalHandle| {
        let blobs = blobs.clone();
        let journal = journal.clone();
        async move {
            journal
                .call(move |store| get_goal(store, &blobs, session, Some(goal)))
                .await
                .unwrap()
                .unwrap()
        }
    };
    let ready = |journal: &JournalHandle| {
        let journal = journal.clone();
        async move {
            journal
                .call(|store| store.ready_goals(crate::now_ms() + 60_000, None, 8))
                .await
                .unwrap()
                .into_iter()
                .map(|record| record.id)
                .collect::<Vec<_>>()
        }
    };
    let parked = view(&journal).await;
    assert_eq!(parked.record.checkpoint.status, GoalStatusKind::Waiting);
    assert_eq!(parked.reason.as_deref(), Some(ENGINE_DISABLED_RUN_REASON));
    assert!(ready(&journal).await.is_empty());
    drop(first);

    // The next daemon starts with the engine up and goals kept paused.
    let mut settings = crate::settings::Settings::default();
    settings.goals.resume_after_restart = false;
    let mut second = supervisor(&paths, &journal, false, Some(settings));
    second.recover_goals().await.unwrap();
    assert_eq!(second.goals_paused_at_startup(), 1);
    let paused = view(&journal).await;
    assert_eq!(paused.record.checkpoint.status, GoalStatusKind::Paused);
    assert_eq!(paused.reason.as_deref(), Some("RuntimeStopped"));
    assert!(ready(&journal).await.is_empty());

    second
        .control_goal(GoalRequest {
            id: CommandId::new(),
            session_id: session,
            command: GoalUserCommand::Resume {
                target: target(&paused),
                retry_item: None,
            },
        })
        .await
        .unwrap();
    let resumed = view(&journal).await;
    assert_eq!(resumed.record.checkpoint.status, GoalStatusKind::Running);
    assert_eq!(ready(&journal).await, [goal]);
    drop(second);
    worker.abort();
}
