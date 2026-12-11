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
        let session = SessionId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: session,
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd: directory.path().to_str().unwrap().into(),
                    name: "Engine test".into(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap();
        let id = CommandId::new();
        control::apply(
            &mut store,
            &blobs,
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
        Self {
            _directory: directory,
            store,
            blobs,
            session,
            goal: GoalId(id.0),
        }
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
        let child = SessionId::new();
        self.store
            .execute_agent(
                &AgentRequest {
                    id: CommandId::new(),
                    command: AgentCommand::Spawn(Box::new(SpawnAgent {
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
                AgentActor::User,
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
