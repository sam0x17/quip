mod setup;

use super::permissions::PermissionView;
use super::*;
use quip_store::AgentActor;
use std::{fs::Permissions, os::unix::fs::PermissionsExt};

const FULL: GoalSettings = GoalSettings {
    permissions: AgentPermissions::FULL,
    browser: true,
};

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
            FULL,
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
                tools: None,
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
        FULL,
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

/// Closing an attempt must answer even the calls that never got
/// far enough to create an invocation. Otherwise the next prompt
/// would appear in the middle of a tool group.
#[test]
fn cancelling_a_goal_closes_prepared_and_unstarted_calls_before_chat() {
    for (cancel_first, prepared) in [(true, false), (true, true), (false, false), (false, true)] {
        let mut fixture = Fixture::new();
        let run = fixture.claim();
        let lease = run.lease();
        let args = serde_json::json!({"command": "echo fixture"});
        let mut message = Message::text(Role::Assistant, "Checking.");
        for name in ["first", "next"] {
            message
                .content
                .push(ContentBlock::tool_call(name, "bash", args.clone()));
        }
        fixture.execute(Command::AppendNode {
            session_id: fixture.session,
            branch_id: run.branch_id,
            expected_revision: fixture
                .store
                .get_branch(run.branch_id)
                .unwrap()
                .context_revision,
            id: NodeId::new(),
            payload: NodePayload::Message(message),
            lease: Some(lease),
            consume_mail: None,
        });
        let id = ToolInvocationId::new();
        fixture.execute(Command::PrepareTool {
            lease,
            id,
            call_id: "first".into(),
            name: "bash".into(),
            arguments: args,
            effect: EffectKind::Mutating,
        });
        if !prepared {
            fixture.execute(Command::StartTool { lease, id });
            fixture.execute(Command::SettleTool {
                lease,
                id,
                outcome: ToolOutcome {
                    content: vec![ContentBlock::text("recorded")],
                    is_error: false,
                    structured_content: serde_json::Value::Null,
                },
            });
        }
        let stop = |fixture: &mut Fixture| {
            fixture.control(
                GoalUserCommand::Cancel {
                    target: target(&fixture.view()),
                },
                true,
            );
        };
        if cancel_first {
            stop(&mut fixture);
        } else {
            fixture.control(
                GoalUserCommand::Pause {
                    target: target(&fixture.view()),
                },
                true,
            );
        }
        fixture.execute(Command::SetRunState {
            lease,
            state: RunState::Paused,
            reason: Some("paused".into()),
        });
        fixture.settle(&run, true);
        if !cancel_first {
            stop(&mut fixture);
        }
        assert_eq!(
            fixture.view().record.checkpoint.status,
            GoalStatusKind::Cancelled
        );
        assert!(fixture.store.active_run(fixture.session).unwrap().is_none());
        fixture.execute(Command::BeginTurn {
            id: RunId::new(),
            session_id: fixture.session,
            branch_id: run.branch_id,
            expected_revision: fixture
                .store
                .get_branch(run.branch_id)
                .unwrap()
                .context_revision,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, "Continue in chat."),
            from_queue: None,
            supersede: None,
        });
        let tools = fixture.store.list_run_tools(run.id, None, 10).unwrap();
        assert_eq!(tools.len(), 2);
        for call in tools {
            assert_eq!(call.state, ToolState::Settled);
            assert!(call.result_node_id.is_some());
            let outcome = call.outcome.unwrap();
            let skipped = prepared || call.id != id;
            assert_eq!(outcome.is_error, skipped);
            assert_eq!(
                outcome.content,
                vec![ContentBlock::text(if skipped {
                    quip_store::SUPERSEDED_CALL
                } else {
                    "recorded"
                })]
            );
        }
    }
}

/// An interrupted call reported either side of cancellation must not
/// strand the chat after its goal releases the active slot.
#[test]
fn goal_cancel_keeps_a_lost_tool_result_before_or_after_attempt_settlement() {
    for (cancel_first, check_process) in
        [(false, false), (true, false), (false, true), (true, true)]
    {
        let mut fixture = Fixture::new();
        let run = fixture.claim();
        let lease = run.lease();
        let id = ToolInvocationId::new();
        let arguments = serde_json::json!({"path": "target", "content": "change"});
        let mut message = Message::text(Role::Assistant, "Writing.");
        message.content.push(ContentBlock::tool_call(
            "write-1",
            "write",
            arguments.clone(),
        ));
        fixture.execute(Command::AppendNode {
            session_id: fixture.session,
            branch_id: run.branch_id,
            expected_revision: fixture
                .store
                .get_branch(run.branch_id)
                .unwrap()
                .context_revision,
            id: NodeId::new(),
            payload: NodePayload::Message(message),
            lease: Some(lease),
            consume_mail: None,
        });
        fixture.execute(Command::PrepareTool {
            lease,
            id,
            call_id: "write-1".into(),
            name: "write".into(),
            arguments,
            effect: EffectKind::Mutating,
        });
        fixture.execute(Command::StartTool { lease, id });
        if check_process {
            fixture.execute(Command::BindToolProcess {
                id,
                lease,
                process: ProcessIdentity {
                    pid: 4123,
                    start_identity: "then".into(),
                    boot_identity: "boot".into(),
                    process_group: None,
                },
            });
        }
        let cancel = |fixture: &mut Fixture| {
            fixture.control(
                GoalUserCommand::Cancel {
                    target: target(&fixture.view()),
                },
                true,
            );
        };
        if cancel_first {
            cancel(&mut fixture);
        }
        fixture.execute(Command::MarkToolUncertain {
            lease,
            id,
            reason: "interrupted".into(),
        });
        fixture.settle(&run, true);
        if !cancel_first {
            assert_eq!(
                fixture.view().record.checkpoint.status,
                GoalStatusKind::Blocked
            );
            if check_process {
                let before = fixture.view();
                let replace = GoalRequest {
                    id: CommandId::new(),
                    session_id: fixture.session,
                    command: GoalUserCommand::Replace {
                        target: target(&before),
                        spec: GoalSpec {
                            objective: "Another task".into(),
                            criteria: vec![],
                        },
                    },
                };
                assert!(matches!(
                    control::apply(&mut fixture.store, &fixture.blobs, &replace, true),
                    Err(StoreError::Busy(_))
                ));
                assert_eq!(fixture.view(), before);
            }
            cancel(&mut fixture);
        }
        let cancelled = fixture.view();
        assert_eq!(
            cancelled.record.checkpoint.status,
            GoalStatusKind::Cancelled
        );
        assert_eq!(cancelled.record.slot, GoalSlot::History);
        assert!(cancelled.record.checkpoint.attempt.is_none());
        if check_process {
            let stopped = fixture.store.active_run(fixture.session).unwrap().unwrap();
            let request = CommandRequest::new(Command::BeginTurn {
                session_id: fixture.session,
                branch_id: run.branch_id,
                id: RunId::new(),
                expected_revision: fixture
                    .store
                    .get_branch(run.branch_id)
                    .unwrap()
                    .context_revision,
                user_node_id: NodeId::new(),
                message: Message::text(Role::User, "inspect progress"),
                from_queue: None,
                supersede: Some(stopped.lease()),
            });
            assert!(matches!(
                fixture.store.execute(&request, crate::now_ms()),
                Err(StoreError::Conflict(_))
            ));
            fixture.store.set_process_exit_check(|_| true);
            fixture.store.execute(&request, crate::now_ms()).unwrap();
            assert!(fixture.store.get_tool(id).unwrap().result_node_id.is_some());
            continue;
        }
        assert!(fixture.store.active_run(fixture.session).unwrap().is_none());
        assert!(fixture.store.next_goal_wake().unwrap().is_none());
        let tool = fixture.store.get_tool(id).unwrap();
        assert_eq!(tool.state, ToolState::Settled);
        assert!(tool.result_node_id.is_some());
        let outcome = tool.outcome.unwrap();
        assert!(outcome.is_error);
        assert_eq!(outcome.structured_content["outcome_unknown"], true);

        // Reopening reuses the same receipt. No retry of the old call.
        fixture.control(
            GoalUserCommand::Reopen {
                target: target(&cancelled),
            },
            true,
        );
        assert_ne!(fixture.claim().id, run.id);
    }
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
        FULL,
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
        config.engine_routes = Some(Arc::new(crate::engine::EngineRoutes::unpublished(&config)));
    }
    let live = settings.map(|settings| {
        let store = crate::settings::SettingsStore::open(&paths.config).unwrap();
        Arc::new(crate::settings::LiveSettings::new(
            crate::settings::SettingsBaseline::new(store, None, settings),
        ))
    });
    Supervisor::new(config, paths, journal.clone(), live, false).unwrap()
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
    let journal = JournalHandle::new(sender);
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
                    tools: None,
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

const NO_SHELL: AgentPermissions = AgentPermissions {
    shell: false,
    ..AgentPermissions::FULL
};

fn settings(permissions: AgentPermissions) -> GoalSettings {
    GoalSettings {
        permissions,
        browser: true,
    }
}

impl Fixture {
    /// Spawns a child of the fixture's chat whose parent gave it
    /// `permissions`, and returns how its goal work would see `settings`.
    fn child_view(
        &mut self,
        permissions: AgentPermissions,
        settings: GoalSettings,
    ) -> PermissionView {
        let child = self.spawn(permissions);
        let mut view = None;
        // The store refuses an operation that changes no goal, after the
        // read the test needs.
        let _ = self.store.execute_goal_operation(
            &self.blobs,
            CommandId::new(),
            &(child, "view"),
            crate::now_ms(),
            |tx| {
                view = Some(PermissionView::of(tx, child, settings)?);
                Ok(())
            },
        );
        view.unwrap()
    }

    /// Spawns a child of the fixture's chat whose parent gave it
    /// `permissions`.
    fn spawn(&mut self, permissions: AgentPermissions) -> SessionId {
        self.spawn_as(permissions, AgentActor::User)
    }

    fn spawn_as(&mut self, permissions: AgentPermissions, actor: AgentActor) -> SessionId {
        let child = SessionId::new();
        self.store
            .execute_agent(
                &AgentRequest {
                    id: CommandId::new(),
                    command: AgentCommand::Spawn(Box::new(SpawnAgent {
                        context: None,
                        effort: None,
                        reason: None,
                        id: child,
                        parent_id: self.session,
                        branch_id: BranchId::new(),
                        parent_goal: None,
                        name: "Child".into(),
                        objective: "Check the fixture.".into(),
                        model: None,
                        permissions,
                        workspace: AgentWorkspace::Shared,
                    })),
                },
                actor,
                &quip_store::AgentPolicy::new("fixture-qwen".into()),
                &self.blobs,
                2,
            )
            .unwrap();
        child
    }

    fn execute(&mut self, command: Command) {
        self.store
            .execute(&CommandRequest::new(command), crate::now_ms())
            .unwrap();
    }

    /// Runs an attempt whose calls were each refused for `capability` by
    /// `source`, then settles it under `settings` and returns whether its
    /// work waits for a permission.
    fn refused(&mut self, refusals: &[(&str, &str)], settings: GoalSettings) -> bool {
        let lease = self.claim().lease();
        for (capability, source) in refusals {
            let id = ToolInvocationId::new();
            self.execute(Command::PrepareTool {
                lease,
                id,
                call_id: id.to_string(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": "true"}),
                effect: EffectKind::Mutating,
            });
            self.execute(Command::SettleTool {
                lease,
                id,
                outcome: ToolOutcome {
                    content: vec![ContentBlock::text("Refused.")],
                    is_error: true,
                    structured_content: serde_json::json!({
                        "permission_denied": {"capability": capability, "source": source},
                        "not_started": true,
                    }),
                },
            });
        }
        self.execute(Command::SetRunState {
            lease,
            state: RunState::Completed,
            reason: None,
        });
        settle(
            &mut self.store,
            &self.blobs,
            self.goal,
            lease,
            true,
            settings,
        )
        .unwrap()
    }
}

#[test]
fn a_call_the_settings_refused_blocks_on_it_without_a_charge() {
    let mut fixture = Fixture::new();
    assert!(fixture.refused(
        &[("browser", "settings"), ("file_write", "settings")],
        settings(AgentPermissions::RESEARCH)
    ));
    let view = fixture.view();
    assert_eq!(view.record.checkpoint.status, GoalStatusKind::Blocked);
    assert_eq!(view.work_items[0].consecutive_unchanged, 0);
    assert_eq!(
        view.reason.as_deref(),
        Some(
            "Needs file writes. Turn them on with /permissions or in /settings, under Agent \
             permissions and coordination, and the goal resumes by itself."
        )
    );
    assert_eq!(fixture.store.next_goal_wake().unwrap(), None);
}

/// Neither a parent's assignment nor unreadable settings can be lifted by
/// turning something on, so their refusals keep the no-progress charge.
#[test]
fn refusals_the_settings_cannot_lift_keep_the_no_progress_charge() {
    for source in ["assignment", "workspace", "settings_unreadable"] {
        let mut fixture = Fixture::new();
        assert!(
            !fixture.refused(&[("shell", source)], settings(NO_SHELL)),
            "{source}"
        );
        let view = fixture.view();
        assert_eq!(view.record.checkpoint.status, GoalStatusKind::Waiting);
        assert_eq!(view.work_items[0].consecutive_unchanged, 1);
    }
}

/// A settings refusal that no grant could lift, such as one of browser tools
/// on a daemon without a browser, or that the settings lifted since, is
/// charged like any attempt without progress, so it cannot keep the goal
/// from stopping on its third.
#[test]
fn settings_refusals_no_grant_is_needed_for_are_charged() {
    let no_browser = GoalSettings {
        permissions: AgentPermissions {
            browser: false,
            ..AgentPermissions::FULL
        },
        browser: false,
    };
    for (capability, settings) in [("browser", no_browser), ("shell", FULL)] {
        let mut fixture = Fixture::new();
        assert!(
            !fixture.refused(&[(capability, "settings")], settings),
            "{capability}"
        );
        let view = fixture.view();
        assert_eq!(view.record.checkpoint.status, GoalStatusKind::Waiting);
        assert_eq!(view.work_items[0].consecutive_unchanged, 1);
    }
}

/// A child's goal work counts only what the settings keep from its cap.
#[test]
fn a_child_waits_only_for_what_the_settings_keep_from_its_cap() {
    let mut fixture = Fixture::new();
    let keys = |key: &str| vec![key.to_owned()];
    // The parent kept the shell from the child, and so do the settings:
    // nothing a settings change could give, so a report that needs the
    // shell blocks nothing.
    let overlap = fixture.child_view(NO_SHELL, settings(NO_SHELL));
    assert!(!overlap.restricts(AgentCapability::Shell));
    assert_eq!(overlap.needs(&keys("shell")), None);
    assert_eq!(overlap.unverified(), None);
    // An item blocked on the shell anyway, as an older record could be, is
    // readied rather than left waiting for a grant the user cannot give.
    assert!(overlap.releases("shell"));
    let research = fixture.child_view(NO_SHELL, settings(AgentPermissions::RESEARCH));
    assert_eq!(research.needs(&keys("shell")), None);
    assert!(research.needs(&keys("file_write")).is_some());
    assert!(!research.releases("file_write"));
    assert!(
        fixture
            .child_view(NO_SHELL, settings(AgentPermissions::FULL))
            .releases("file_write")
    );
}

#[test]
fn a_wake_readies_work_the_settings_allow_or_no_grant_could_and_leaves_a_pause() {
    fn wake(fixture: &mut Fixture, permissions: Option<AgentPermissions>) -> bool {
        let record = fixture.store.get_goal(fixture.goal).unwrap();
        permissions::wake_permission_goal(
            &mut fixture.store,
            &fixture.blobs,
            &record,
            permissions.map(settings),
        )
        .unwrap()
    }
    fn block(fixture: &mut Fixture) {
        block_work(
            &mut fixture.store,
            &fixture.blobs,
            fixture.goal,
            BlockReason::Permission {
                permission: "shell".into(),
                next_action: "Needs shell commands.".into(),
            },
        )
        .unwrap();
    }
    let mut fixture = Fixture::new();
    block(&mut fixture);
    assert!(wake(&mut fixture, Some(NO_SHELL)));
    // Settings that cannot be read ready nothing.
    assert!(wake(&mut fixture, None));
    assert_eq!(
        fixture.view().record.checkpoint.status,
        GoalStatusKind::Blocked
    );
    assert!(!wake(&mut fixture, Some(AgentPermissions::FULL)));
    let running = fixture.view();
    assert_eq!(running.record.checkpoint.status, GoalStatusKind::Running);
    assert!(fixture.store.next_goal_wake().unwrap().is_some());

    block(&mut fixture);
    let blocked = fixture.view();
    fixture.control(
        GoalUserCommand::Pause {
            target: target(&blocked),
        },
        true,
    );
    assert!(!wake(&mut fixture, Some(AgentPermissions::FULL)));
    assert_eq!(
        fixture.view().record.checkpoint.status,
        GoalStatusKind::Paused
    );

    // A child's work blocked on what its parent kept from it, as an older
    // record could be, is readied: no settings change could give it.
    let mut fixture = Fixture::new();
    let child = fixture.spawn(NO_SHELL);
    fixture.session = child;
    let id = CommandId::new();
    control::apply(
        &mut fixture.store,
        &fixture.blobs,
        &GoalRequest {
            id,
            session_id: child,
            command: GoalUserCommand::Create {
                spec: GoalSpec {
                    objective: "Check the fixture.".into(),
                    criteria: Vec::new(),
                },
            },
        },
        true,
    )
    .unwrap();
    fixture.goal = GoalId(id.0);
    block(&mut fixture);
    assert!(!wake(&mut fixture, Some(NO_SHELL)));
    assert_eq!(
        fixture.view().record.checkpoint.status,
        GoalStatusKind::Running
    );
}

impl Fixture {
    /// Records `update` for the run under `lease`, as its executor would.
    fn record(&mut self, lease: RunLease, update: ModelRetryUpdate) {
        self.store
            .execute(
                &CommandRequest::new(Command::RecordModelRetry { lease, update }),
                crate::now_ms(),
            )
            .unwrap();
    }

    /// Blocks the run under `lease` on a final model failure after
    /// `retries` scheduled retries, as its executor does.
    fn fail(&mut self, lease: RunLease, retries: u32, cause: Option<TransientCause>, error: &str) {
        for attempt in 1..=retries {
            self.record(
                lease,
                ModelRetryUpdate::Schedule {
                    attempt,
                    max_attempts: retries,
                    delay_ms: 10,
                    cause: TransientCause::ServerError,
                    error: "Service Unavailable".into(),
                },
            );
            self.record(lease, ModelRetryUpdate::Begin);
        }
        self.record(
            lease,
            ModelRetryUpdate::Fail {
                retry_after_ms: None,
                attempt: retries,
                max_attempts: retries,
                cause,
                error: error.into(),
                reason: format!("Backend: {error}"),
            },
        );
    }

    fn settle(&mut self, run: &Run, engine_available: bool) {
        settle(
            &mut self.store,
            &self.blobs,
            self.goal,
            run.lease(),
            engine_available,
            FULL,
        )
        .unwrap();
    }

    /// Waits until the goal's backoff has passed.
    fn wait_for_backoff(&self) {
        let wake = self.store.next_goal_wake().unwrap().unwrap();
        std::thread::sleep(Duration::from_millis(
            wake.saturating_sub(crate::now_ms()) + 5,
        ));
    }
}

#[test]
fn a_stop_racing_a_final_failure_preserves_retry_after_on_resume() {
    let mut fixture = Fixture::new();
    let run = fixture.claim();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::RequestRunStopPause { lease: run.lease() }),
            crate::now_ms(),
        )
        .unwrap();
    let earliest = crate::now_ms() + 60_000;
    fixture.record(
        run.lease(),
        ModelRetryUpdate::Fail {
            retry_after_ms: Some(60_000),
            attempt: 0,
            max_attempts: 0,
            cause: Some(TransientCause::ServerError),
            error: "Busy".into(),
            reason: "Backend busy".into(),
        },
    );
    let stopped = fixture.store.get_run(run.id).unwrap();
    assert_eq!(stopped.state, RunState::Paused);
    fixture.settle(&run, true);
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
    let resumed = fixture.view();
    assert_eq!(resumed.record.checkpoint.status, GoalStatusKind::Waiting);
    let work = &resumed.work_items[0];
    assert_eq!(work.consecutive_unchanged, 0);
    assert!(work.eligible_at.unwrap() >= earliest);
    assert_eq!(fixture.store.next_goal_wake().unwrap(), work.eligible_at);
}

/// A model request that failed transiently after its retries leaves the
/// goal waiting out its backoff, not blocked, and the work item names the
/// failure and the retries before it.
#[test]
fn a_transient_model_failure_backs_off_and_names_the_failure() {
    let mut fixture = Fixture::new();
    let run = fixture.claim();
    fixture.fail(
        run.lease(),
        2,
        Some(TransientCause::ServerError),
        "Bad Gateway",
    );
    fixture.settle(&run, true);
    let view = fixture.view();
    assert_eq!(view.record.checkpoint.status, GoalStatusKind::Waiting);
    assert!(view.reason.as_deref().unwrap().contains("Backoff"));
    let item = &view.work_items[0];
    assert_eq!(item.consecutive_unchanged, 1);
    assert_eq!(
        item.last_failure.as_deref(),
        Some("Bad Gateway (after 2 retries)")
    );
    assert!(item.eligible_at.is_some());

    // The next attempt resumes the blocked run with a fresh retry budget.
    fixture.wait_for_backoff();
    let resumed = fixture.claim();
    assert_eq!(resumed.id, run.id);
    assert_eq!(resumed.model_retry, None);
}

/// A command the attempt left running in the background decides what the
/// attempt did, so a transient model failure after it waits for the
/// command's exit, as any other ending of the attempt would, and is not
/// charged.
#[test]
fn a_transient_failure_waits_for_a_command_the_attempt_left_running() {
    let mut fixture = Fixture::new();
    let run = fixture.claim();
    let lease = run.lease();
    let tool = ToolInvocationId::new();
    fixture.execute(Command::PrepareTool {
        lease,
        id: tool,
        call_id: tool.to_string(),
        name: "bash".into(),
        arguments: serde_json::json!({"command": "cargo build"}),
        effect: EffectKind::Unknown,
    });
    fixture.execute(Command::StartTool { lease, id: tool });
    let job = JobId::new();
    let now = crate::now_ms();
    assert!(
        fixture
            .store
            .record_job(
                &quip_store::NewJob {
                    id: job,
                    session_id: fixture.session,
                    run_id: run.id,
                    tool_id: tool,
                    command: "cargo build".into(),
                    process: ProcessIdentity {
                        pid: 4123,
                        start_identity: "start".into(),
                        boot_identity: "boot".into(),
                        process_group: Some(4123),
                    },
                    started_at: now,
                    timeout_at: now + 120_000,
                },
                quip_store::JobLimits::default(),
                now,
            )
            .unwrap()
    );
    fixture.execute(Command::SettleTool {
        lease,
        id: tool,
        outcome: ToolOutcome {
            content: vec![ContentBlock::text("Running in the background.")],
            is_error: false,
            structured_content: serde_json::json!({"job_id": job}),
        },
    });
    fixture.fail(lease, 2, Some(TransientCause::ServerError), "Bad Gateway");
    fixture.settle(&run, true);

    let view = fixture.view();
    assert_eq!(view.record.checkpoint.status, GoalStatusKind::Waiting);
    let reason = view.reason.unwrap();
    assert!(
        reason.contains(&format!("Job {{ job: {job:?} }}")),
        "{reason}"
    );
    let item = &view.work_items[0];
    assert_eq!(item.consecutive_unchanged, 0);
    assert_eq!(item.last_failure, None);
    assert_eq!(item.eligible_at, None);
}

/// A deliberate engine stop is never charged, before or after a transient
/// failure, and leaves the failure the item keeps as it was.
#[test]
fn an_engine_stop_during_the_attempt_leaves_the_count_unchanged() {
    let mut fixture = Fixture::new();
    let run = fixture.revoke(false);
    assert_eq!(fixture.view().work_items[0].consecutive_unchanged, 0);
    let record = fixture.store.get_goal(fixture.goal).unwrap();
    wake_engine_goal(&mut fixture.store, &fixture.blobs, &record).unwrap();

    let resumed = fixture.claim();
    assert_eq!(resumed.id, run.id);
    fixture.fail(
        resumed.lease(),
        0,
        Some(TransientCause::Connect),
        "connection refused",
    );
    fixture.settle(&resumed, true);
    let failed = fixture.view();
    assert_eq!(failed.work_items[0].consecutive_unchanged, 1);

    fixture.wait_for_backoff();
    fixture.revoke(false);
    let waiting = fixture.view();
    assert_eq!(waiting.record.checkpoint.status, GoalStatusKind::Waiting);
    assert_eq!(waiting.reason.as_deref(), Some(ENGINE_DISABLED_RUN_REASON));
    assert_eq!(waiting.work_items[0].consecutive_unchanged, 1);
    assert_eq!(
        waiting.work_items[0].last_failure.as_deref(),
        Some("connection refused")
    );
}

/// A lasting model failure, such as a refused credential, still blocks the
/// goal at once on the run's reason, even after a transient one was
/// retried, and charges nothing.
#[test]
fn a_lasting_model_failure_still_blocks_the_goal_at_once() {
    let mut fixture = Fixture::new();
    let run = fixture.claim();
    fixture.fail(run.lease(), 1, None, "Unauthorized");
    fixture.settle(&run, true);
    let view = fixture.view();
    assert_eq!(view.record.checkpoint.status, GoalStatusKind::Blocked);
    let reason = view.reason.unwrap();
    assert!(reason.contains("Dependency"), "{reason}");
    assert!(reason.contains("Backend: Unauthorized"), "{reason}");
    assert!(!reason.contains("last model failure"), "{reason}");
    assert_eq!(view.work_items[0].consecutive_unchanged, 0);
    assert_eq!(view.work_items[0].last_failure, None);
}

/// A goal that made no progress names the model failure that ended its
/// last attempt in its reason.
#[test]
fn a_no_progress_block_names_the_last_model_failure() {
    use quip_agent::goals::GoalBlock;
    let record = Fixture::new();
    let mut goal = read_goal(&record.blobs, &record.store.get_goal(record.goal).unwrap()).unwrap();
    let mut no_progress = None;
    for (attempt, now) in [(1u64, 0), (2, 1_000), (3, 6_000)] {
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: attempt,
        };
        let revision = goal.revision();
        goal.apply(
            Authority::Controller,
            revision,
            GoalCommand::Claim {
                item: WorkItemId(1),
                lease,
                mail: false,
            },
            now,
        )
        .unwrap();
        let progress = goal.work()[&WorkItemId(1)].progress.clone();
        let revision = goal.revision();
        no_progress = Some(
            goal.apply(
                Authority::Controller,
                revision,
                GoalCommand::Settle {
                    lease,
                    progress,
                    directive: AttemptDirective::TransientFailure {
                        retry_not_before: None,
                        pending: None,
                        error: "Service Unavailable (after 2 retries)".into(),
                    },
                },
                now,
            )
            .unwrap()
            .status,
        );
    }
    let Some(GoalStatus::Blocked { block }) = no_progress else {
        panic!("expected a block, got {no_progress:?}");
    };
    assert_eq!(
        blocked_reason(&goal, &block),
        "NoProgress { item: WorkItemId(1) }; last model failure: Service Unavailable (after 2 \
         retries)"
    );
    // Any other block keeps its plain reason.
    assert_eq!(
        blocked_reason(&goal, &GoalBlock::MissingCompletionEvidence),
        "MissingCompletionEvidence"
    );
}

/// An attempt that a transient model failure ended is charged as one
/// without progress even when the settings refused one of its calls: the
/// backend stopped it, not the permission.
#[test]
fn a_transient_failure_is_charged_even_after_a_settings_refusal() {
    let mut fixture = Fixture::new();
    let run = fixture.claim();
    let id = ToolInvocationId::new();
    fixture.execute(Command::PrepareTool {
        lease: run.lease(),
        id,
        call_id: id.to_string(),
        name: "write".into(),
        arguments: serde_json::json!({"path": "notes.txt", "content": "draft"}),
        effect: EffectKind::Mutating,
    });
    fixture.execute(Command::SettleTool {
        lease: run.lease(),
        id,
        outcome: ToolOutcome {
            content: vec![ContentBlock::text("Refused.")],
            is_error: true,
            structured_content: serde_json::json!({
                "permission_denied": {"capability": "file_write", "source": "settings"},
                "not_started": true,
            }),
        },
    });
    fixture.fail(
        run.lease(),
        0,
        Some(TransientCause::ServerError),
        "Service Unavailable",
    );
    let blocked = settle(
        &mut fixture.store,
        &fixture.blobs,
        fixture.goal,
        run.lease(),
        true,
        settings(AgentPermissions::RESEARCH),
    )
    .unwrap();
    assert!(!blocked, "a transient failure never blocks on a permission");
    let view = fixture.view();
    assert_eq!(view.record.checkpoint.status, GoalStatusKind::Waiting);
    assert_eq!(view.work_items[0].consecutive_unchanged, 1);
    assert_eq!(
        view.work_items[0].last_failure.as_deref(),
        Some("Service Unavailable")
    );
}

/// Leave a stopped turn on a cancelled goal. The process for the first
/// call has no exit evidence yet, and the second call never ran.
fn cancel_during_tool() -> (Fixture, Run, ToolInvocationId) {
    let mut f = Fixture::new();
    let run = f.claim();
    let lease = run.lease();
    let id = ToolInvocationId::new();
    let arguments = serde_json::json!({"command": "echo fixture"});
    let mut group = Message::text(Role::Assistant, "Checking.");
    for call in ["first", "second"] {
        group
            .content
            .push(ContentBlock::tool_call(call, "bash", arguments.clone()));
    }
    f.execute(Command::AppendNode {
        session_id: f.session,
        branch_id: run.branch_id,
        expected_revision: f.store.get_branch(run.branch_id).unwrap().context_revision,
        id: NodeId::new(),
        payload: NodePayload::Message(group),
        lease: Some(lease),
        consume_mail: None,
    });
    f.execute(Command::PrepareTool {
        lease,
        id,
        call_id: "first".into(),
        name: "bash".into(),
        arguments,
        effect: EffectKind::Mutating,
    });
    f.execute(Command::StartTool { lease, id });
    f.execute(Command::BindToolProcess {
        lease,
        id,
        process: ProcessIdentity {
            pid: 4123,
            start_identity: "then".into(),
            boot_identity: "boot".into(),
            process_group: None,
        },
    });
    f.execute(Command::MarkToolUncertain {
        lease,
        id,
        reason: "interrupted".into(),
    });
    f.settle(&run, true);
    f.control(
        GoalUserCommand::Cancel {
            target: target(&f.view()),
        },
        true,
    );
    assert_eq!(f.view().record.slot, GoalSlot::History);
    let stopped = f.store.active_run(f.session).unwrap().unwrap();
    assert_eq!(stopped.id, run.id);
    assert_eq!(stopped.state, RunState::Blocked);
    f.store.set_process_exit_check(|_| true);
    (f, stopped, id)
}

#[test]
fn cancelled_goal_reconciliation_cannot_resume_the_remaining_calls() {
    let (mut f, run, id) = cancel_during_tool();
    f.execute(Command::ReconcileTool {
        id,
        outcome: ToolOutcome {
            content: vec![ContentBlock::text("Checked the first command.")],
            is_error: false,
            structured_content: serde_json::Value::Null,
        },
    });
    assert!(!f.store.session_has_unknown_tool_effects(f.session).unwrap());
    let request = CommandRequest::new(Command::ResumeRun {
        run_id: run.id,
        expected_epoch: run.epoch,
    });
    assert!(matches!(
        f.store.execute(&request, crate::now_ms()),
        Err(StoreError::Conflict(reason)) if reason.contains("goal was cancelled")
    ));
    assert_eq!(f.store.get_run(run.id).unwrap(), run);
    f.execute(Command::BeginTurn {
        session_id: f.session,
        branch_id: run.branch_id,
        id: RunId::new(),
        expected_revision: f.store.get_branch(run.branch_id).unwrap().context_revision,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "Inspect progress."),
        from_queue: None,
        supersede: Some(run.lease()),
    });
    let calls = f.store.list_run_tools(run.id, None, 10).unwrap();
    assert_eq!(calls.len(), 2);
    for call in calls {
        assert!(call.result_node_id.is_some());
        assert_eq!(call.outcome.unwrap().is_error, call.id != id);
    }
}

#[test]
fn cancelled_goal_with_legacy_unknown_effect_keeps_the_slot_free_for_recovery() {
    let (mut f, run, id) = cancel_during_tool();
    // Older versions ended the run before the missing result was available.
    f.execute(Command::SetRunState {
        lease: run.lease(),
        state: RunState::Cancelled,
        reason: Some("goal cancelled".into()),
    });
    assert!(f.store.active_run(f.session).unwrap().is_none());
    let spec = GoalSpec {
        objective: "Start another task.".into(),
        criteria: vec![],
    };
    for command in [
        GoalUserCommand::Create { spec: spec.clone() },
        GoalUserCommand::Queue { spec },
    ] {
        let request = GoalRequest {
            id: CommandId::new(),
            session_id: f.session,
            command,
        };
        assert!(matches!(
            control::apply(&mut f.store, &f.blobs, &request, true),
            Err(StoreError::Conflict(reason)) if reason.contains("Send a new message")
        ));
        assert!(f.store.active_goal(f.session).unwrap().is_none());
        assert!(f.store.next_queued_goal(f.session).unwrap().is_none());
        assert!(f.store.session_has_unknown_tool_effects(f.session).unwrap());
    }
    f.execute(Command::BeginTurn {
        session_id: f.session,
        branch_id: run.branch_id,
        id: RunId::new(),
        expected_revision: f.store.get_branch(run.branch_id).unwrap().context_revision,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "Inspect progress."),
        from_queue: None,
        supersede: None,
    });
    assert!(f.store.get_tool(id).unwrap().result_node_id.is_some());
    assert!(!f.store.session_has_unknown_tool_effects(f.session).unwrap());
}

/// An answer may borrow a stopped goal run. If it is interrupted between
/// asking for tools and preparing them, cancelling the goal must still
/// leave the transcript ready for the next ordinary prompt.
#[test]
fn a_cancelled_goal_closes_the_borrowed_answers_unstarted_calls() {
    interrupted_answer(false);
}

#[test]
fn a_cancelled_goals_borrowed_answer_keeps_unverified_process_evidence() {
    interrupted_answer(true);
}

fn interrupted_answer(started: bool) {
    let mut fixture = Fixture::new();
    let child = fixture.spawn(AgentPermissions::FULL);
    let run = fixture.claim();
    if started {
        fixture.control(
            GoalUserCommand::Pause {
                target: target(&fixture.view()),
            },
            true,
        );
    }
    fixture.execute(Command::SetRunState {
        lease: run.lease(),
        state: if started {
            RunState::Paused
        } else {
            RunState::Blocked
        },
        reason: Some(
            if started {
                "paused"
            } else {
                "model output reached its length limit"
            }
            .into(),
        ),
    });
    fixture.settle(&run, true);
    assert_eq!(
        fixture.view().record.checkpoint.status,
        if started {
            GoalStatusKind::Paused
        } else {
            GoalStatusKind::Blocked
        }
    );
    fixture
        .store
        .execute_agent(
            &AgentRequest {
                id: CommandId::new(),
                command: AgentCommand::SendMail(Box::new(AgentMail {
                    id: MailId::new(),
                    from: child,
                    to: fixture.session,
                    reply_to: None,
                    kind: MailKind::Question,
                    body: "What changed?".into(),
                    attachments: Vec::new(),
                })),
            },
            AgentActor::User,
            &quip_store::AgentPolicy::new("fixture-qwen".into()),
            &fixture.blobs,
            crate::now_ms(),
        )
        .unwrap();
    let quip_store::AgentClaim::Started(answer) = fixture
        .store
        .try_claim_agent_turn_with(
            fixture.session,
            "fixture-qwen",
            PausedRootMail::OneTurn,
            crate::now_ms(),
        )
        .unwrap()
    else {
        panic!("expected a one-turn answer");
    };
    assert_eq!(answer.run.id, run.id);
    assert!(answer.answer.is_some_and(|a| a.resumed.is_some()));
    let lease = answer.run.lease();
    let mut message = Message::text(Role::Assistant, "Checking.");
    let args = serde_json::json!({"command":"echo fixture"});
    for name in ["first", "next"] {
        message
            .content
            .push(ContentBlock::tool_call(name, "bash", args.clone()));
    }
    let revision = |fixture: &Fixture| {
        fixture
            .store
            .get_branch(run.branch_id)
            .unwrap()
            .context_revision
    };
    fixture.execute(Command::AppendNode {
        session_id: fixture.session,
        branch_id: run.branch_id,
        expected_revision: revision(&fixture),
        id: NodeId::new(),
        payload: NodePayload::Message(message),
        lease: Some(lease),
        consume_mail: None,
    });
    let id = ToolInvocationId::new();
    if started {
        fixture.execute(Command::PrepareTool {
            lease,
            id,
            call_id: "first".into(),
            name: "bash".into(),
            arguments: args,
            effect: EffectKind::Mutating,
        });
        fixture.execute(Command::StartTool { lease, id });
        fixture.execute(Command::BindToolProcess {
            lease,
            id,
            process: ProcessIdentity {
                pid: 4123,
                start_identity: "then".into(),
                boot_identity: "boot".into(),
                process_group: None,
            },
        });
    }
    fixture.control(
        GoalUserCommand::Cancel {
            target: target(&fixture.view()),
        },
        true,
    );
    if started {
        fixture.execute(Command::MarkToolUncertain {
            lease,
            id,
            reason: "interrupted".into(),
        });
    } else {
        fixture.execute(Command::SetRunState {
            lease,
            state: RunState::Interrupted,
            reason: Some("interrupted before preparation".into()),
        });
    }
    fixture
        .store
        .end_stopped_answer_run(run.id, crate::now_ms())
        .unwrap();
    let before = fixture.store.get_run(run.id).unwrap();
    let retained = started.then(|| fixture.store.get_tool(id).unwrap());
    for _ in 0..2 {
        fixture
            .store
            .settle_agent_turn(run.id, crate::now_ms())
            .unwrap();
        if let Some(tool) = &retained {
            assert_eq!(fixture.store.get_tool(id).unwrap(), *tool);
            assert_eq!(
                fixture.store.active_run(fixture.session).unwrap(),
                Some(before.clone())
            );
        } else {
            assert!(fixture.store.active_run(fixture.session).unwrap().is_none());
        }
    }
    let enter = CommandRequest::new(Command::BeginTurn {
        from_queue: None,
        id: RunId::new(),
        session_id: fixture.session,
        branch_id: run.branch_id,
        expected_revision: revision(&fixture),
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "Continue in chat."),
        supersede: started.then(|| before.lease()),
    });
    if started {
        assert!(matches!(
            fixture.store.execute(&enter, crate::now_ms()),
            Err(StoreError::Conflict(_))
        ));
        fixture.store.set_process_exit_check(|p| p.pid == 4123);
    }
    let result = fixture.store.execute(&enter, crate::now_ms()).unwrap();
    assert_eq!(
        fixture.store.execute(&enter, crate::now_ms()).unwrap(),
        result
    );
    let tools = fixture.store.list_run_tools(run.id, None, 10).unwrap();
    assert_eq!(tools.len(), 2);
    for tool in tools {
        assert_eq!(tool.state, ToolState::Settled);
        assert!(tool.result_node_id.is_some());
        let outcome = tool.outcome.unwrap();
        assert!(outcome.is_error);
        if started && tool.id == id {
            assert_eq!(outcome.structured_content["outcome_unknown"], true);
        } else {
            assert_eq!(
                outcome.content,
                vec![ContentBlock::text(quip_store::SUPERSEDED_CALL)]
            );
        }
    }
}

#[test]
fn a_goal_blocked_by_a_truncated_summary_can_resume_after_restart() {
    let current = quip_agent::executor::ExecutorError::Context(
        quip_agent::compaction::CompactionError::TruncatedSummary.to_string(),
    )
    .to_string();
    assert_eq!(current, SUMMARY_LENGTH_LIMIT);
    let empty =
        quip_agent::executor::ExecutorError::Context(CompactionError::EmptySummary.to_string())
            .to_string();
    assert_eq!(empty, EMPTY_SUMMARY);
    let tool_call = quip_agent::executor::ExecutorError::Context(
        CompactionError::ToolCallingSummary.to_string(),
    )
    .to_string();
    assert_eq!(tool_call, TOOL_SUMMARY);
    let named = CompactionError::NamedToolSummary("read").to_string();
    assert!(!retryable_failure(
        &CompactionError::NamedToolSummary("unknown-tool").to_string()
    ));
    let oversized = CompactionError::ReconstructionTooLarge {
        tokens: 4200,
        limit: 4096,
    }
    .to_string();
    for reason in [
        "executor invariant: summary remained truncated after the permitted output retry",
        current.as_str(),
        "executor invariant: summary was empty",
        empty.as_str(),
        "executor invariant: summary provider failed: invalid request: summary attempted a tool call",
        "executor invariant: summary attempted a tool call",
        tool_call.as_str(),
        named.as_str(),
        oversized.as_str(),
    ] {
        assert!(!retryable_failure(&format!("{reason} extra")));
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let path = directory.path().join("journal.sqlite3");
        let mut store = Store::open(&path).unwrap();
        let blobs = BlobStore::open(directory.path().join("blobs")).unwrap();
        let (session, goal) = create_goal(&mut store, &blobs, directory.path());
        let mut fixture = Fixture {
            _directory: directory,
            store,
            blobs,
            session,
            goal,
        };
        let run = fixture.claim();
        let lease = run.lease();
        let id = ToolInvocationId::new();
        fixture.execute(Command::PrepareTool {
            lease,
            id,
            call_id: id.to_string(),
            name: "edit".into(),
            arguments: serde_json::json!({}),
            effect: EffectKind::Mutating,
        });
        fixture.execute(Command::StartTool { lease, id });
        fixture.execute(Command::SettleTool {
            lease,
            id,
            outcome: ToolOutcome {
                content: vec![ContentBlock::text("Done.")],
                is_error: false,
                structured_content: serde_json::Value::Null,
            },
        });
        fixture.execute(Command::SetRunState {
            lease,
            state: RunState::Blocked,
            reason: Some(reason.into()),
        });
        fixture.settle(&run, true);
        let held = fixture.view();
        assert_eq!(held.record.checkpoint.status, GoalStatusKind::Blocked);
        assert!(held.reason.as_deref().unwrap().contains("/goal resume"));
        if summary_tool_attempt(reason) {
            assert!(held.reason.as_deref().unwrap().contains("No tool ran"));
            if reason == named {
                assert!(held.reason.as_deref().unwrap().contains("read"));
            }
            let card = session_card_goal(&fixture.store, &fixture.blobs, session)
                .unwrap()
                .unwrap();
            assert_eq!(
                card.blocked_on.as_deref(),
                Some("tool request during compaction · /goal resume")
            );
        }
        let tool = fixture.store.get_tool(id).unwrap();
        drop(fixture.store);
        fixture.store = Store::open(&path).unwrap();
        assert_eq!(fixture.view(), held);
        assert_eq!(fixture.store.next_goal_wake().unwrap(), None);
        fixture.control(
            GoalUserCommand::Resume {
                target: target(&held),
                retry_item: None,
            },
            true,
        );
        let record = fixture.store.get_goal(goal).unwrap();
        let (resumed, turn, _) = claim(&mut fixture.store, &fixture.blobs, &record)
            .unwrap()
            .unwrap();
        assert_eq!(resumed.id, lease.run_id);
        assert_eq!(resumed.epoch, lease.epoch + 2);
        assert!(!turn.retry_output);
        assert_eq!(fixture.store.get_tool(id).unwrap(), tool);
    }
}

#[test]
fn only_rejected_tool_calls_allow_explicit_goal_output_recovery() {
    for reason in [
        TOOL_ARGUMENTS_TOO_LARGE,
        TOOL_ARGUMENTS_INVALID,
        "executor invariant: assistant tool arguments exceed journal record capacity; no calls executed",
    ] {
        assert!(!retryable_failure(&format!("{reason} extra")));
        let mut fixture = Fixture::new();
        let run = fixture.claim();
        fixture.execute(Command::SetRunState {
            lease: run.lease(),
            state: RunState::Blocked,
            reason: Some(reason.into()),
        });
        fixture.settle(&run, true);
        let held = fixture.view();
        assert_eq!(held.record.checkpoint.status, GoalStatusKind::Blocked);
        assert!(held.reason.as_deref().unwrap().contains("/goal resume"));
        assert_eq!(fixture.store.next_goal_wake().unwrap(), None);
        fixture.control(
            GoalUserCommand::Resume {
                target: target(&held),
                retry_item: None,
            },
            true,
        );
        let record = fixture.store.get_goal(fixture.goal).unwrap();
        let (resumed, turn, _) = claim(&mut fixture.store, &fixture.blobs, &record)
            .unwrap()
            .unwrap();
        assert_eq!(resumed.id, run.id);
        assert!(turn.retry_output);
    }
    assert!(!retryable_failure(
        "Protocol: tool call arguments are not valid JSON"
    ));
}

#[test]
fn a_context_change_can_resume_only_the_held_goal_turn() {
    let mut f = Fixture::new();
    let run = f.claim();
    let mut settings = f.store.chat_model_preferences(f.session).unwrap();
    let model = "qwen4-standard";
    f.store
        .observe_chat_window(f.session, settings.revision, model, 524_288)
        .unwrap();
    let offer = ContextReduction {
        model: model.into(),
        revision: settings.revision,
        requested: 524_288,
        suggested: 180_224,
    };
    f.execute(Command::SetRunState {
        lease: run.lease(),
        state: RunState::Blocked,
        reason: Some(offer.reason()),
    });
    f.settle(&run, true);
    let held = f.view();
    assert_eq!(held.record.checkpoint.status, GoalStatusKind::Blocked);
    assert!(held.stopped_chat_turn.is_none());
    assert!(held.reason.as_deref().unwrap().contains("/goal resume"));
    let blocked = f.store.active_run(f.session).unwrap().unwrap();
    assert_eq!(ContextReduction::from_run(&blocked), Some(offer));
    assert_eq!(f.store.next_goal_wake().unwrap(), None);

    // Saving the smaller size alone must not start work. The controller
    // still needs an explicit resume of this goal revision.
    settings.context_tokens = Some(131_072);
    f.store
        .set_chat_model_preferences(f.session, settings, crate::now_ms())
        .unwrap();
    assert_eq!(f.view(), held);
    assert_eq!(
        f.store.active_run(f.session).unwrap(),
        Some(blocked.clone())
    );
    assert_eq!(f.store.next_goal_wake().unwrap(), None);
    f.control(
        GoalUserCommand::Resume {
            target: target(&held),
            retry_item: None,
        },
        true,
    );
    let record = f.store.get_goal(f.goal).unwrap();
    let (resumed, turn, _) = claim(&mut f.store, &f.blobs, &record).unwrap().unwrap();
    assert_eq!(resumed.id, blocked.id);
    assert_eq!(resumed.epoch, blocked.epoch + 1);
    assert!(!turn.retry_output);
}

#[test]
fn retrying_after_capacity_returns_preserves_the_original_window() {
    for reason in [
        chat_models::CONTEXT_CHANGED,
        chat_models::NO_SMALLER_WINDOW,
        crate::engine::EngineRoutes::UNTRACKED_WINDOW,
    ] {
        let mut f = Fixture::new();
        let run = f.claim();
        let mut settings = f.store.chat_model_preferences(f.session).unwrap();
        settings.context_tokens = Some(524_288);
        let saved = f
            .store
            .set_chat_model_preferences(f.session, settings, crate::now_ms())
            .unwrap();
        f.execute(Command::SetRunState {
            lease: run.lease(),
            state: RunState::Blocked,
            reason: Some(reason.into()),
        });
        f.settle(&run, true);
        let held = f.view();
        assert_eq!(held.record.checkpoint.status, GoalStatusKind::Blocked);
        assert_eq!(f.store.next_goal_wake().unwrap(), None);
        assert!(!retryable_failure(&format!("{reason} extra")));
        f.control(
            GoalUserCommand::Resume {
                target: target(&held),
                retry_item: None,
            },
            true,
        );
        assert_eq!(f.claim().id, run.id);
        assert_eq!(f.store.chat_model_preferences(f.session).unwrap(), saved);
    }
}

#[test]
fn a_similar_error_cannot_release_a_goal_dependency() {
    let mut fixture = Fixture::new();
    let run = fixture.claim();
    fixture.execute(Command::SetRunState {
        lease: run.lease(),
        state: RunState::Blocked,
        reason: Some(format!("{LEGACY_SUMMARY_LIMIT} (unexpected failure)")),
    });
    fixture.settle(&run, true);
    let held = fixture.view();
    let result = control::apply(
        &mut fixture.store,
        &fixture.blobs,
        &GoalRequest {
            id: CommandId::new(),
            session_id: fixture.session,
            command: GoalUserCommand::Resume {
                target: target(&held),
                retry_item: None,
            },
        },
        true,
    );
    assert!(result.is_err());
    assert_eq!(fixture.view(), held);
}
