use quip_store::{
    AgentActor, AgentExecution, AgentPolicy, BlobStore, CommandDisposition, GOAL_EVENT_MEDIA_TYPE,
    GOAL_STATE_MEDIA_TYPE, InputAdvance, Store, StoreError,
};
use quip_types::*;
use std::{fs::Permissions, num::NonZeroU16, os::unix::fs::PermissionsExt, path::PathBuf};

#[path = "agents/activity.rs"]
mod activity;
#[path = "agents/answers.rs"]
mod answers;
#[path = "agents/cancel_active.rs"]
mod cancel_active;
#[path = "agents/child_model.rs"]
mod child_model;
#[path = "agents/comms.rs"]
mod comms;
#[path = "agents/context.rs"]
mod context;
#[path = "agents/environment.rs"]
mod environment;
#[path = "agents/external.rs"]
mod external;
#[path = "agents/goal_clear.rs"]
mod goal_clear;
#[path = "agents/imported_timers.rs"]
mod imported_timers;
#[path = "agents/jobs.rs"]
mod jobs;
#[path = "agents/listing.rs"]
mod listing;
#[path = "agents/obligations.rs"]
mod obligations;
#[path = "agents/secret_use.rs"]
mod secret_use;
#[path = "agents/setup.rs"]
mod setup;
#[path = "agents/surfaces.rs"]
mod surfaces;
#[path = "agents/timer_jobs.rs"]
mod timer_jobs;
#[path = "agents/timers.rs"]
mod timers;
#[path = "agents/wake_timers.rs"]
mod wake_timers;

struct Fixture {
    _directory: tempfile::TempDir,
    path: PathBuf,
    store: Store,
    blobs: BlobStore,
    root: SessionId,
    branch: BranchId,
    environment: EnvironmentId,
    policy: AgentPolicy,
}

const RESEARCH: AgentPermissions = AgentPermissions {
    files: AgentFileAccess::Read,
    shell: false,
    browser: true,
    spawn: true,
};

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let path = directory.path().join("journal.sqlite3");
        let blobs = BlobStore::open(directory.path().join("blobs")).unwrap();
        let mut store = Store::open(&path).unwrap();
        let root = SessionId::new();
        let branch = BranchId::new();
        let environment = EnvironmentId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: root,
                    branch_id: branch,
                    parent_id: None,
                    cwd: "/tmp".into(),
                    name: "Parent chat".into(),
                    environment: Some(environment),
                    tools: None,
                }),
                1,
            )
            .unwrap();
        Self {
            _directory: directory,
            path,
            store,
            blobs,
            root,
            branch,
            environment,
            policy: AgentPolicy::new("fixture-qwen".into()),
        }
    }

    fn operation(
        &mut self,
        actor: AgentActor,
        request: &AgentRequest,
    ) -> quip_store::Result<AgentExecution> {
        self.store
            .execute_agent(request, actor, &self.policy, &self.blobs, 2)
    }

    fn spawn(&mut self, parent: SessionId) -> AgentRecord {
        let request = child_request(parent);
        let outcome = self.operation(AgentActor::User, &request).unwrap().outcome;
        let AgentCommandResult::Agent(agent) = outcome.result else {
            panic!("expected agent receipt");
        };
        *agent
    }

    fn room(&self, parent: SessionId) -> u16 {
        self.store.agent_spawn_room(parent, &self.policy).unwrap()
    }

    fn run(&mut self, session_id: SessionId, branch_id: BranchId) -> RunLease {
        let receipt = self
            .store
            .execute(
                &CommandRequest::new(Command::BeginRun {
                    id: RunId::new(),
                    session_id,
                    branch_id,
                }),
                2,
            )
            .unwrap();
        let CommandResult::Run(run) = receipt.result else {
            panic!("expected run");
        };
        run.lease()
    }

    fn run_agent(&mut self, agent: &AgentRecord) -> RunLease {
        self.operation(AgentActor::Controller, &change(agent, AgentState::Running))
            .unwrap();
        self.run(agent.id, agent.branch_id)
    }

    fn reopen(&mut self) {
        self.store = Store::open(&self.path).unwrap();
    }
}

/// The eight characters Quip's prose shows for an ID: its random end.
fn short_id(id: impl std::fmt::Display) -> String {
    let id = id.to_string();
    id[id.len() - 8..].to_owned()
}

fn child_request(parent: SessionId) -> AgentRequest {
    AgentRequest {
        id: CommandId::new(),
        command: AgentCommand::Spawn(Box::new(SpawnAgent {
            effort: None,
            reason: None,
            context: None,
            id: SessionId::new(),
            parent_id: parent,
            branch_id: BranchId::new(),
            parent_goal: None,
            name: "Research child".into(),
            objective: "Read the local fixture and summarize the result for me.".into(),
            model: None,
            permissions: RESEARCH,
            workspace: AgentWorkspace::Research,
        })),
    }
}

fn send(
    from: SessionId,
    to: SessionId,
    kind: MailKind,
    reply_to: Option<MailId>,
    body: &str,
) -> AgentRequest {
    AgentRequest {
        id: CommandId::new(),
        command: AgentCommand::SendMail(Box::new(AgentMail {
            id: MailId::new(),
            from,
            to,
            reply_to,
            kind,
            body: body.into(),
            attachments: Vec::new(),
        })),
    }
}

fn accepted(execution: AgentExecution) -> AgentMailEnvelope {
    let AgentCommandResult::Mail(mail) = execution.outcome.result else {
        panic!("expected mail receipt");
    };
    *mail
}

fn change(child: &AgentRecord, state: AgentState) -> AgentRequest {
    AgentRequest {
        id: CommandId::new(),
        command: AgentCommand::Update {
            id: child.id,
            expected_revision: child.revision,
            state,
            reason: None,
            result: None,
        },
    }
}

fn version(fixture: &Fixture) -> u32 {
    rusqlite::Connection::open(&fixture.path)
        .unwrap()
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap()
}

#[test]
fn managed_registration_is_atomic_lazy_and_replays_the_pinned_child() {
    let mut fixture = Fixture::new();
    assert_eq!(version(&fixture), 1);
    assert!(
        fixture
            .store
            .list_agents(fixture.root, None, 10)
            .unwrap()
            .is_empty()
    );
    let root = fixture.root;
    let request = child_request(root);
    let AgentCommand::Spawn(spec) = &request.command else {
        panic!("expected spawn spec");
    };
    let mut invalid = request.clone();
    let AgentCommand::Spawn(invalid_spec) = &mut invalid.command else {
        panic!("expected spawn spec");
    };
    invalid_spec.branch_id = fixture.branch;
    assert!(matches!(
        fixture.operation(AgentActor::User, &invalid),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(version(&fixture), 1);
    assert!(fixture.store.get_session(spec.id).is_err());
    assert!(
        std::fs::read_dir(fixture.path.parent().unwrap())
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".pre-v"))
    );
    assert!(
        fixture
            .store
            .replay_agent(request.id, &invalid.command, AgentActor::User)
            .unwrap()
            .is_none()
    );

    let lease = fixture.run(root, fixture.branch);
    let actor = AgentActor::Session { id: root, lease };
    let created = fixture.operation(actor, &request).unwrap();
    assert_eq!(created.disposition, CommandDisposition::Applied);
    assert_eq!(version(&fixture), 16);
    let child = fixture.store.get_agent(spec.id).unwrap();
    assert_eq!(child.parent_id, root);
    assert_eq!(child.root_id, root);
    assert_eq!(child.depth, 1);
    assert_eq!(child.branch_id, spec.branch_id);
    assert_eq!(child.model, fixture.policy.model);
    assert_eq!(child.permissions, RESEARCH);
    let session = fixture.store.get_session(child.id).unwrap();
    assert_eq!(session.parent_id, Some(root));
    assert_eq!(session.root_id, root);
    assert_eq!(session.environment, Some(fixture.environment));
    assert_eq!(session.cwd, "/tmp");
    assert_eq!(session.active_branch, child.branch_id);
    let events = fixture
        .store
        .read_events(created.outcome.first_event - 1, 10)
        .unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[2].session_id, root);
    assert!(matches!(&events[2].event, Event::AgentChanged(agent) if **agent == child));

    fixture.reopen();
    fixture.store.recover_interrupted(4).unwrap();
    let replay = fixture.operation(actor, &request).unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    assert_eq!(replay.outcome, created.outcome);
    assert_eq!(
        fixture.store.list_agents(root, None, 10).unwrap(),
        vec![child]
    );
    assert!(matches!(
        fixture.operation(actor, &child_request(root)),
        Err(StoreError::Conflict(_))
    ));
}

const NAME_POOL_SIZE: usize = 45;

#[test]
fn automatic_names_exhaust_each_round_across_the_whole_family() {
    let mut f = Fixture::new();
    let root = f.root;
    f.policy.max_fan_out = NonZeroU16::new(100).unwrap();
    f.policy.root_descendants = f.policy.max_fan_out;

    // An explicitly named child keeps its spelling and reserves that name
    // even for grandchildren on a different branch.
    let mut request = child_request(root);
    let AgentCommand::Spawn(spec) = &mut request.command else {
        unreachable!()
    };
    let named = spec.id;
    spec.name = "GÖDEL".into();
    f.operation(AgentActor::User, &request).unwrap();
    f.policy.automatic_name = true;
    let first = f.spawn(root);
    let mut names = std::collections::HashSet::from([
        "Gödel".to_owned(),
        f.store.get_session(first.id).unwrap().name,
    ]);
    for i in 2..NAME_POOL_SIZE {
        let child = f.spawn(if i % 2 == 0 { root } else { first.id });
        let name = f.store.get_session(child.id).unwrap().name;
        assert!(!name.contains(' '), "{name}");
        assert!(names.insert(name.clone()), "{name}");
    }
    assert_eq!(names.len(), NAME_POOL_SIZE);
    for name in ["Hinton", "Merleau-Ponty", "LeCun"] {
        assert!(names.contains(name), "{name}");
    }
    f.reopen();
    assert_eq!(f.store.get_session(named).unwrap().name, "GÖDEL");
    for _ in 0..NAME_POOL_SIZE {
        let child = f.spawn(root);
        let name = f.store.get_session(child.id).unwrap().name;
        let base = name.strip_suffix(" 2").unwrap();
        assert!(names.remove(base), "{name}");
    }
    assert!(names.is_empty());
    let child = f.spawn(root);
    assert!(f.store.get_session(child.id).unwrap().name.ends_with(" 3"));
}

#[test]
fn replay_and_rename_do_not_return_an_automatic_name_to_the_pool() {
    let mut f = Fixture::new();
    f.policy.automatic_name = true;
    let request = child_request(f.root);
    let AgentCommand::Spawn(spec) = &request.command else {
        unreachable!()
    };
    f.operation(AgentActor::User, &request).unwrap();
    let original = f.store.get_session(spec.id).unwrap();
    f.reopen();
    let replay = f.operation(AgentActor::User, &request).unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    assert_eq!(f.store.get_session(spec.id).unwrap().name, original.name);
    f.store
        .execute(
            &CommandRequest::new(Command::RenameSession {
                session_id: spec.id,
                expected_revision: original.metadata_revision,
                name: "Review".into(),
            }),
            3,
        )
        .unwrap();
    for _ in 1..NAME_POOL_SIZE {
        let next = f.spawn(f.root);
        let name = f.store.get_session(next.id).unwrap().name;
        assert_ne!(name, original.name);
        assert!(!name.contains(' '));
        f.operation(AgentActor::Controller, &change(&next, AgentState::Complete))
            .unwrap();
    }
    let next = f.spawn(f.root);
    assert!(f.store.get_session(next.id).unwrap().name.ends_with(" 2"));
}

#[test]
fn a_spawned_child_runs_on_its_parents_selected_model() {
    let mut fixture = Fixture::new();
    // A parent with no selection leaves its child on the first listed model.
    let first = fixture.spawn(fixture.root);
    assert_eq!(
        fixture.store.chat_model_preferences(first.id).unwrap(),
        ChatModelPreferences::default()
    );
    let opus = "claude/claude-opus-5-5";
    fixture
        .store
        .set_chat_model_preferences(
            fixture.root,
            ChatModelPreferences {
                revision: 0,
                model: Some(opus.into()),
                agent_route: None,
                thinking: Some(ReasoningLevel::Low),
                context_tokens: Some(32_768),
                encourage_side_agents: Some(false),
                scoped_models: vec![opus.into(), "fixture-qwen".into()],
                scoped_thinking: [("fixture-qwen".into(), ThinkingLevel::High)].into(),
                effort: Some("max".into()),
                context_by_model: [
                    (opus.into(), 1_000_000),
                    ("claude/claude-haiku-4-5".into(), 200_000),
                ]
                .into(),
            },
            3,
        )
        .unwrap();
    let child = fixture.spawn(fixture.root);
    fixture.reopen();
    assert_eq!(
        fixture
            .store
            .chat_model_preferences(fixture.root)
            .unwrap()
            .encourage_side_agents,
        Some(false)
    );
    let inherited = ChatModelPreferences {
        revision: 0,
        model: Some(opus.into()),
        agent_route: None,
        thinking: Some(ReasoningLevel::Low),
        context_tokens: Some(32_768),
        encourage_side_agents: None,
        scoped_models: Vec::new(),
        scoped_thinking: Default::default(),
        effort: Some("max".into()),
        context_by_model: [(opus.into(), 1_000_000)].into(),
    };
    assert_eq!(
        fixture.store.chat_model_preferences(child.id).unwrap(),
        inherited
    );
    // Legacy callers have no resolved catalog. Their records retain the daemon alias.
    assert_eq!(child.model, fixture.policy.model);
    // A grandchild inherits through its parent, and a replayed spawn writes
    // nothing new.
    let grandchild = fixture.spawn(child.id);
    assert_eq!(
        fixture.store.chat_model_preferences(grandchild.id).unwrap(),
        inherited
    );
    // Naming the daemon model would switch providers here. A caller
    // without a resolved selection cannot authorize this change.
    let mut named = child_request(fixture.root);
    let AgentCommand::Spawn(spec) = &mut named.command else {
        unreachable!()
    };
    spec.model = Some(fixture.policy.model.clone());
    let named_id = spec.id;
    assert!(matches!(
        fixture.operation(AgentActor::User, &named),
        Err(StoreError::Invalid(_))
    ));
    assert!(fixture.store.get_session(named_id).is_err());
    // The parent's later change does not move a running child.
    let parent = fixture.store.chat_model_preferences(fixture.root).unwrap();
    fixture
        .store
        .set_chat_model_preferences(
            fixture.root,
            ChatModelPreferences {
                model: Some("fixture-qwen".into()),
                ..parent
            },
            4,
        )
        .unwrap();
    assert_eq!(
        fixture.store.chat_model_preferences(child.id).unwrap(),
        inherited
    );
}

#[test]
fn a_child_is_bounded_by_its_parent_and_not_by_the_settings_ceiling() {
    fn full(parent: SessionId) -> AgentRequest {
        let mut request = child_request(parent);
        let AgentCommand::Spawn(spec) = &mut request.command else {
            panic!("expected spawn");
        };
        spec.permissions = AgentPermissions::FULL;
        spec.workspace = AgentWorkspace::Shared;
        request
    }
    fn started(fixture: &mut Fixture, request: &AgentRequest) -> AgentRecord {
        let outcome = fixture
            .operation(AgentActor::User, request)
            .unwrap()
            .outcome;
        let AgentCommandResult::Agent(agent) = outcome.result else {
            panic!("expected agent receipt");
        };
        *agent
    }
    let mut fixture = Fixture::new();
    // Settings without the shell, which the runtime applies live.
    fixture.policy.root_permissions.shell = false;
    let root = fixture.root;
    let child = started(&mut fixture, &full(root));
    assert_eq!(child.permissions, AgentPermissions::FULL);
    let grandchild = started(&mut fixture, &full(child.id));
    assert_eq!(grandchild.permissions, AgentPermissions::FULL);
    // A research parent's cap still bounds its children.
    let research = fixture.spawn(root);
    assert!(matches!(
        fixture.operation(AgentActor::User, &full(research.id)),
        Err(StoreError::Invalid(_))
    ));
    fixture.policy.root_permissions.spawn = false;
    assert!(matches!(
        fixture.operation(AgentActor::User, &child_request(root)),
        Err(StoreError::Invalid(_))
    ));
}

/// The preflight a spawn makes before it prepares a worktree compares the
/// child's cap with its parent's, or full access under a root chat, never
/// with the settings, and still refuses any child while the settings turn
/// sub-agents off. It registers nothing.
#[test]
fn spawn_preflight_compares_with_the_parents_cap_and_refuses_while_spawn_is_off() {
    fn spec(parent: SessionId, permissions: AgentPermissions) -> SpawnAgent {
        let AgentCommand::Spawn(mut spec) = child_request(parent).command else {
            panic!("expected spawn");
        };
        spec.permissions = permissions;
        spec.workspace = AgentWorkspace::Shared;
        *spec
    }
    let mut fixture = Fixture::new();
    let root = fixture.root;
    // Read-only settings, which the runtime applies live.
    fixture.policy.root_permissions = RESEARCH;
    let preflight = |fixture: &Fixture, spec: &SpawnAgent| {
        fixture
            .store
            .preflight_agent_spawn(AgentActor::User, &fixture.policy, spec)
    };
    let full = spec(root, AgentPermissions::FULL);
    preflight(&fixture, &full).unwrap();
    assert!(matches!(
        fixture.store.get_agent(full.id),
        Err(StoreError::NotFound { .. })
    ));

    let research = fixture.spawn(root);
    assert_eq!(research.permissions, RESEARCH);
    preflight(&fixture, &spec(research.id, RESEARCH)).unwrap();
    let wider = preflight(&fixture, &spec(research.id, AgentPermissions::FULL));
    assert!(
        matches!(&wider, Err(StoreError::Invalid(reason)) if reason == "child permissions must be within the parent's"),
        "{wider:?}"
    );

    fixture.policy.root_permissions.spawn = false;
    let off = preflight(&fixture, &full);
    assert!(
        matches!(&off, Err(StoreError::Invalid(reason)) if reason == "sub-agents are turned off in the agent permissions"),
        "{off:?}"
    );
    fixture.policy.root_permissions = AgentPermissions::FULL;
    preflight(&fixture, &full).unwrap();
}

/// A spawn that named only some permissions is recovered after a restart
/// like a complete one when the child has each field it named, or more,
/// as a request that repeated the settings stores, and its result is the
/// receipt. One whose child lacks a field it named stays unknown.
#[test]
fn restart_recovers_a_spawn_that_named_only_some_permissions() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let lease = fixture.run(root, fixture.branch);
    let no_shell = AgentPermissions {
        shell: false,
        ..AgentPermissions::FULL
    };
    let spawn = |fixture: &mut Fixture, named: serde_json::Value| {
        let objective = format!("Edit the fixture without {named}.");
        let id = tool_call(
            fixture,
            lease,
            "agent_spawn",
            serde_json::json!({"objective": objective, "workspace": "shared",
                "permissions": named}),
            EffectKind::Mutating,
        );
        let receipt = fixture
            .operation(
                AgentActor::Session { id: root, lease },
                &AgentRequest {
                    id: CommandId(id.0),
                    command: AgentCommand::Spawn(Box::new(SpawnAgent {
                        effort: None,
                        reason: None,
                        context: None,
                        id: SessionId(id.0),
                        parent_id: root,
                        branch_id: BranchId(id.0),
                        parent_goal: None,
                        name: "Agent".into(),
                        objective,
                        model: None,
                        permissions: no_shell,
                        workspace: AgentWorkspace::Shared,
                    })),
                },
            )
            .unwrap()
            .outcome;
        (id, receipt)
    };
    let named = spawn(&mut fixture, serde_json::json!({"shell": false}));
    let repeated = spawn(&mut fixture, serde_json::json!({"browser": false}));
    let contradicted = spawn(&mut fixture, serde_json::json!({"shell": true}));

    fixture.reopen();
    fixture.store.recover_interrupted(13).unwrap();
    for (id, receipt) in [named, repeated] {
        let recovered = fixture.store.get_tool(id).unwrap();
        assert_eq!(recovered.state, ToolState::Settled);
        let outcome = recovered.outcome.unwrap();
        assert!(!outcome.is_error);
        let receipt = serde_json::to_value(receipt).unwrap();
        assert_eq!(outcome.structured_content, receipt);
        assert_eq!(outcome.content, [ContentBlock::text(receipt.to_string())]);
    }
    assert_eq!(
        fixture.store.get_tool(contradicted.0).unwrap().state,
        ToolState::OutcomeUnknown
    );
}

#[test]
fn spawn_room_is_read_only_and_scoped_to_the_current_tree() {
    let mut f = Fixture::new();
    let root = f.root;
    f.policy.root_fan_out = NonZeroU16::new(5);
    f.policy.root_descendants = NonZeroU16::new(3).unwrap();
    f.policy.max_fan_out = NonZeroU16::new(1).unwrap();
    let head = f.store.session_head(root).unwrap();
    assert_eq!(f.room(root), 3);
    assert_eq!(version(&f), 1);
    assert_eq!(f.store.session_head(root).unwrap(), head);

    let other = SessionId::new();
    f.store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: other,
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: "/tmp".into(),
                name: "Other root".into(),
                environment: Some(f.environment),
                tools: None,
            }),
            2,
        )
        .unwrap();
    f.spawn(other);
    assert_eq!(f.room(root), 3);

    let first = f.spawn(root);
    assert_eq!(f.room(first.id), 1);
    let grandchild = f.spawn(first.id);
    assert_eq!(f.room(first.id), 0);
    assert_eq!(f.room(grandchild.id), 0);
    assert_eq!(f.room(root), 1);
    let second = f.spawn(root);
    assert_eq!(f.room(second.id), 0);
    assert!(matches!(
        f.operation(AgentActor::User, &child_request(second.id)),
        Err(StoreError::Busy(reason)) if reason.contains("3 active descendants")
    ));
    f.policy.root_descendants = NonZeroU16::new(2).unwrap();
    assert_eq!(f.room(root), 0);
    f.policy.root_descendants = NonZeroU16::new(3).unwrap();
    f.operation(
        AgentActor::User,
        &change(&grandchild, AgentState::Cancelled),
    )
    .unwrap();
    assert_eq!(f.room(first.id), 1);
    assert_eq!(f.room(second.id), 1);
    assert_eq!(f.room(root), 1);
    assert_eq!(f.room(other), 2);
}

#[test]
fn spawn_room_respects_live_permissions_and_the_parents_assignment() {
    let mut f = Fixture::new();
    let root = f.root;
    let mut request = child_request(root);
    let AgentCommand::Spawn(spec) = &mut request.command else {
        unreachable!()
    };
    spec.permissions.spawn = false;
    let restricted = spec.id;
    f.operation(AgentActor::User, &request).unwrap();
    let child = f.spawn(root);
    assert_eq!(f.room(restricted), 0);
    let available = (f.room(root), f.room(child.id));
    assert!(available.0 > 0 && available.1 > 0);

    f.policy.root_permissions.spawn = false;
    assert_eq!((f.room(root), f.room(child.id)), (0, 0));
    f.policy.root_permissions.spawn = true;
    assert_eq!((f.room(root), f.room(child.id)), available);
    assert_eq!(f.room(restricted), 0);
}

#[test]
fn spawn_room_checks_paused_and_terminal_assignments_up_the_tree() {
    for (actor, state) in [
        (AgentActor::User, AgentState::Paused),
        (AgentActor::Controller, AgentState::Complete),
        (AgentActor::Controller, AgentState::Failed),
        (AgentActor::User, AgentState::Cancelled),
    ] {
        let mut f = Fixture::new();
        f.policy.max_depth = NonZeroU16::new(3).unwrap();
        let parent = f.spawn(f.root);
        let child = f.spawn(parent.id);
        assert!(f.room(parent.id) > 0 && f.room(child.id) > 0);
        f.operation(actor, &change(&parent, state)).unwrap();
        assert_eq!(f.room(parent.id), 0, "{state:?}");
        assert_eq!(f.room(child.id), 0, "{state:?} ancestor");
        assert!(f.room(f.root) > 0);
    }
}

#[test]
fn spawn_room_follows_goal_admission_for_the_whole_tree() {
    for status in [GoalStatusKind::Paused, GoalStatusKind::Blocked] {
        let mut f = Fixture::new();
        let root = f.root;
        let child = f.spawn(root);
        let checkpoint = GoalCheckpoint {
            controller_revision: 1,
            status,
            wake_at: None,
            attempt: None,
            state: f
                .blobs
                .put(b"1".as_slice(), GOAL_STATE_MEDIA_TYPE, 1)
                .unwrap(),
        };
        f.store
            .execute_goal_operation(&f.blobs, CommandId::new(), &"create", 2, |tx| {
                tx.create_goal(GoalId::new(), root, GoalSlot::Active, checkpoint)?;
                Ok(())
            })
            .unwrap();
        // A blocked goal can still delegate. A paused goal holds the tree.
        for parent in [root, child.id] {
            let AgentCommand::Spawn(spec) = child_request(parent).command else {
                unreachable!()
            };
            let allowed = f
                .store
                .preflight_agent_spawn(AgentActor::User, &f.policy, &spec)
                .is_ok();
            assert_eq!(allowed, status == GoalStatusKind::Blocked);
            assert_eq!(f.room(parent) > 0, allowed);
        }
    }
}

#[test]
fn paused_children_release_slots_while_waiting_and_blocked_assignments_keep_them() {
    let mut f = Fixture::new();
    let root = f.root;
    f.policy.max_fan_out = NonZeroU16::new(2).unwrap();
    let paused = f.spawn(root);
    f.operation(AgentActor::User, &change(&paused, AgentState::Paused))
        .unwrap();
    assert_eq!(f.room(root), 2);
    let blocked = f.spawn(root);
    let lease = f.run_agent(&blocked);
    run_state(&mut f, lease, RunState::Blocked);
    assert_eq!(f.room(root), 1);
    let waiting = f.spawn(root);
    f.operation(
        AgentActor::Controller,
        &change(&waiting, AgentState::Waiting),
    )
    .unwrap();
    assert_eq!(f.room(root), 0);
    assert!(matches!(
        f.operation(AgentActor::User, &child_request(root)),
        Err(StoreError::Busy(reason)) if reason.contains("limit 2")
    ));
    // A blocked run can remain in the journal after its owner is paused.
    let blocked = f.store.get_agent(blocked.id).unwrap();
    f.operation(AgentActor::User, &change(&blocked, AgentState::Paused))
        .unwrap();
    assert_eq!(f.room(root), 1);
}

#[test]
fn a_saved_paused_tree_releases_both_limits_and_resume_rechecks_them() {
    let mut f = Fixture::new();
    let root = f.root;
    f.policy.root_descendants = NonZeroU16::new(4).unwrap();
    let mut old = Vec::new();
    for nested in [1, 1, 2, 2] {
        let child = f.spawn(root);
        for _ in 0..nested {
            let descendant = f.spawn(child.id);
            f.operation(AgentActor::User, &change(&descendant, AgentState::Paused))
                .unwrap();
        }
        f.operation(AgentActor::User, &change(&child, AgentState::Paused))
            .unwrap();
        old.push(f.store.get_agent(child.id).unwrap());
    }
    f.reopen();
    let visible = f
        .store
        .mailbox_summary(root, quip_store::MailView::STOPPED, 5)
        .unwrap();
    assert!(visible.active_agents.is_empty());
    assert_eq!(f.room(root), 4);
    let replacement = f.spawn(root);
    for _ in 0..3 {
        f.spawn(replacement.id);
    }
    let resume = change(&old[0], AgentState::Pending);
    assert!(matches!(
        f.operation(AgentActor::User, &resume),
        Err(StoreError::Busy(reason)) if reason.contains("4 active descendants")
    ));
    assert_eq!(f.store.get_agent(old[0].id).unwrap(), old[0]);
    f.operation(
        AgentActor::User,
        &change(&replacement, AgentState::Cancelled),
    )
    .unwrap();
    f.operation(AgentActor::User, &resume).unwrap();
    assert_eq!(f.room(root), 3);
    for child in &old[1..] {
        assert_eq!(&f.store.get_agent(child.id).unwrap(), child);
    }
}

#[test]
fn root_fan_out_and_live_descendants_cover_spawn_and_reopen() {
    let mut f = Fixture::new();
    let root = f.root;
    f.policy.root_fan_out = Some(NonZeroU16::new(32).unwrap());
    f.policy.root_descendants = AgentSettings::root_descendants(16);
    let first = f.spawn(root);
    let finished = f.spawn(root);
    f.operation(
        AgentActor::Controller,
        &change(&finished, AgentState::Complete),
    )
    .unwrap();
    for _ in 0..4 {
        f.spawn(first.id);
    }
    assert!(matches!(
        f.operation(AgentActor::User, &child_request(first.id)),
        Err(StoreError::Busy(reason)) if reason.contains("limit 4")
    ));
    // Root takes more than four direct children. The grandchildren
    // share its 32 places and the completed assignment does not.
    for _ in 0..27 {
        f.spawn(root);
    }
    let reopen = send(
        root,
        finished.id,
        MailKind::Redirect,
        None,
        "One more check.",
    );
    for request in [child_request(root), reopen.clone()] {
        assert!(matches!(f.operation(AgentActor::User, &request),
            Err(StoreError::Busy(reason)) if reason.contains("32 active descendants")));
    }
    assert_eq!(
        f.store.get_agent(finished.id).unwrap().state,
        AgentState::Complete
    );
    f.policy.root_descendants = NonZeroU16::new(64).unwrap();
    f.policy.root_fan_out = NonZeroU16::new(28);
    assert_eq!(f.room(root), 0);
    assert!(matches!(f.operation(AgentActor::User, &reopen),
        Err(StoreError::Busy(reason)) if reason.contains("limit 28")));
    f.policy.root_fan_out = NonZeroU16::new(29);
    assert_eq!(f.room(root), 1);
    f.operation(AgentActor::User, &reopen).unwrap();
    assert_eq!(f.room(root), 0);
    assert_eq!(
        f.store.get_agent(finished.id).unwrap().state,
        AgentState::Pending
    );
}

#[test]
fn active_children_respect_fan_out_depth_and_inherited_permissions() {
    let mut fixture = Fixture::new();
    fixture.policy.max_fan_out = NonZeroU16::new(1).unwrap();
    let root = fixture.root;
    let child = fixture.spawn(root);
    assert!(matches!(
        fixture.operation(AgentActor::User, &child_request(root)),
        Err(StoreError::Busy(_))
    ));

    let mut escalated = child_request(child.id);
    let AgentCommand::Spawn(spec) = &mut escalated.command else {
        panic!("expected spawn");
    };
    spec.permissions = AgentPermissions::FULL;
    spec.workspace = AgentWorkspace::Shared;
    assert!(matches!(
        fixture.operation(AgentActor::User, &escalated),
        Err(StoreError::Invalid(_))
    ));
    let grandchild = fixture.spawn(child.id);
    assert_eq!(grandchild.depth, 2);
    assert_eq!(grandchild.root_id, root);
    assert!(matches!(
        fixture.operation(AgentActor::User, &child_request(grandchild.id)),
        Err(StoreError::Busy(_))
    ));

    fixture
        .operation(AgentActor::User, &change(&child, AgentState::Paused))
        .unwrap();
    assert!(matches!(
        fixture.operation(
            AgentActor::Controller,
            &change(&grandchild, AgentState::Running)
        ),
        Err(StoreError::Busy(_))
    ));
    let paused = fixture.store.get_agent(child.id).unwrap();
    assert!(matches!(
        fixture.operation(
            AgentActor::Controller,
            &change(&paused, AgentState::Running)
        ),
        Err(StoreError::Conflict(_))
    ));
    fixture
        .operation(AgentActor::User, &change(&paused, AgentState::Pending))
        .unwrap();
    fixture
        .operation(
            AgentActor::Controller,
            &change(&grandchild, AgentState::Running),
        )
        .unwrap();

    let child = fixture.store.get_agent(child.id).unwrap();
    let complete = fixture
        .operation(
            AgentActor::Controller,
            &change(&child, AgentState::Complete),
        )
        .unwrap();
    // The change comes first; the status mail that reports it follows.
    let event = &fixture
        .store
        .read_events(complete.outcome.first_event - 1, 1)
        .unwrap()[0];
    assert_eq!(event.session_id, root);
    assert!(matches!(&event.event, Event::AgentChanged(agent)
        if agent.id == child.id && agent.state == AgentState::Complete && agent.result.is_none()));
    let replacement = fixture.spawn(root);
    assert_ne!(child.id, replacement.id);
}

#[test]
fn typed_messages_are_correlated_bidirectional_and_deduplicated_after_reopen() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let child_lease = fixture.run_agent(&child);
    let parent_lease = fixture.run(root, fixture.branch);
    let parent = AgentActor::Session {
        id: root,
        lease: parent_lease,
    };
    let writer = AgentActor::Session {
        id: child.id,
        lease: child_lease,
    };
    let question = send(
        child.id,
        root,
        MailKind::Question,
        None,
        "Should I check the second fixture?",
    );
    let accepted_question = accepted(fixture.operation(writer, &question).unwrap());
    assert_eq!(
        accepted_question.context.correlation_id,
        accepted_question.item.mail.id
    );
    assert_eq!(accepted_question.context.origin, AgentMailOrigin::Agent);
    let answer = send(
        root,
        child.id,
        MailKind::Answer,
        Some(accepted_question.item.mail.id),
        "Check only the first one.",
    );
    let received_answer = accepted(fixture.operation(parent, &answer).unwrap());
    assert_eq!(
        received_answer.context.correlation_id,
        accepted_question.context.correlation_id
    );
    assert_eq!(received_answer.item.sequence, 1);
    let result = send(
        child.id,
        root,
        MailKind::Result,
        Some(received_answer.item.mail.id),
        "The first fixture passed.",
    );
    let received_result = accepted(fixture.operation(writer, &result).unwrap());
    assert_eq!(
        received_result.context.correlation_id,
        accepted_question.context.correlation_id
    );
    assert_eq!(received_result.item.sequence, 2);

    let direct_user = send(
        root,
        child.id,
        MailKind::Update,
        None,
        "Keep this note for the report.",
    );
    let user = accepted(fixture.operation(AgentActor::User, &direct_user).unwrap());
    assert_eq!(user.context.origin, AgentMailOrigin::User);
    assert_eq!(user.item.sequence, 2);

    let cursor_before = fixture.store.last_event_sequence().unwrap();
    fixture.reopen();
    let new_receipt_id = AgentRequest {
        id: CommandId::new(),
        command: result.command.clone(),
    };
    let historical = fixture.operation(writer, &new_receipt_id).unwrap();
    assert_eq!(historical.disposition, CommandDisposition::Replayed);
    assert_eq!(accepted(historical), received_result);
    assert_eq!(fixture.store.last_event_sequence().unwrap(), cursor_before);
    let inbox = fixture.store.read_agent_inbox(child.id, 0, 10).unwrap();
    assert_eq!(inbox[0].context.as_ref(), Some(&received_answer.context));
    assert_eq!(inbox[1].context.as_ref(), Some(&user.context));
    assert_eq!(fixture.store.mailbox_cursor(child.id).unwrap().consumed, 0);

    assert!(matches!(
        fixture.operation(
            writer,
            &send(child.id, root, MailKind::Redirect, None, "Redirect parent")
        ),
        Err(StoreError::Invalid(_))
    ));
    assert!(matches!(
        fixture.operation(
            parent,
            &send(
                root,
                child.id,
                MailKind::Answer,
                Some(user.item.mail.id),
                "Reply to an update"
            )
        ),
        Err(StoreError::Invalid(_))
    ));
    let sibling = fixture.spawn(root);
    assert!(matches!(
        fixture.operation(
            writer,
            &send(child.id, sibling.id, MailKind::Update, None, "Peer message")
        ),
        Err(StoreError::Invalid(_))
    ));
}

#[test]
fn consuming_a_mail_prefix_and_recording_the_turn_are_atomic() {
    let mut fixture = Fixture::new();
    fixture.policy.max_pending_mail = NonZeroU16::new(1).unwrap();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let lease = fixture.run_agent(&child);
    let first = send(
        root,
        child.id,
        MailKind::Update,
        None,
        "Include the chosen fixture.",
    );
    let first = accepted(fixture.operation(AgentActor::User, &first).unwrap());
    let later = send(
        root,
        child.id,
        MailKind::Update,
        None,
        "Late note for the next turn.",
    );
    assert!(matches!(
        fixture.operation(AgentActor::User, &later),
        Err(StoreError::Busy(_))
    ));
    let append = CommandRequest::new(Command::AppendNode {
        session_id: child.id,
        branch_id: child.branch_id,
        expected_revision: 0,
        id: NodeId::new(),
        payload: NodePayload::Message(Message::text(
            Role::Assistant,
            "Included the chosen fixture.",
        )),
        lease: Some(lease),
        consume_mail: Some(MailConsumption {
            expected_consumed: 0,
            through: first.item.sequence,
        }),
    });
    let before = fixture.store.last_event_sequence().unwrap();
    assert!(matches!(
        fixture.store.execute(&append, 5),
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(fixture.store.last_event_sequence().unwrap(), before);
    assert!(
        fixture
            .store
            .read_branch(child.branch_id, None, 10)
            .unwrap()
            .is_empty()
    );
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::MarkMailDelivered {
                session_id: child.id,
                through: first.item.sequence,
            }),
            5,
        )
        .unwrap();
    let persisted = fixture.store.execute(&append, 5).unwrap();
    assert_eq!(persisted.last_event, persisted.first_event + 1);
    fixture.operation(AgentActor::User, &later).unwrap();
    fixture.reopen();
    assert_eq!(fixture.store.execute(&append, 6).unwrap(), persisted);
    let cursor = fixture.store.mailbox_cursor(child.id).unwrap();
    assert_eq!(
        (cursor.accepted, cursor.delivered, cursor.consumed),
        (2, 1, 1)
    );
    let inbox = fixture
        .store
        .read_agent_inbox(child.id, cursor.consumed, 10)
        .unwrap();
    assert_eq!(inbox[0].item.mail.body, "Late note for the next turn.");
}

#[test]
fn paused_child_blocks_new_execution_but_keeps_the_mail_receipt() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let begin = CommandRequest::new(Command::BeginRun {
        id: RunId::new(),
        session_id: child.id,
        branch_id: child.branch_id,
    });
    assert!(matches!(
        fixture.store.execute(&begin, 2),
        Err(StoreError::Conflict(_))
    ));
    fixture
        .operation(AgentActor::Controller, &change(&child, AgentState::Running))
        .unwrap();
    let alternate = BranchId::new();
    for command in [
        Command::ForkBranch {
            session_id: child.id,
            id: alternate,
            from: None,
        },
        Command::SelectBranch {
            session_id: child.id,
            expected_revision: 0,
            branch_id: alternate,
        },
    ] {
        fixture
            .store
            .execute(&CommandRequest::new(command), 2)
            .unwrap();
    }
    assert!(matches!(
        fixture.store.execute(
            &CommandRequest::new(Command::BeginRun {
                id: RunId::new(),
                session_id: child.id,
                branch_id: alternate,
            }),
            2
        ),
        Err(StoreError::Conflict(_))
    ));
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::SelectBranch {
                session_id: child.id,
                expected_revision: 1,
                branch_id: child.branch_id,
            }),
            2,
        )
        .unwrap();
    let lease = fixture.run(child.id, child.branch_id);
    let writer = AgentActor::Session {
        id: child.id,
        lease,
    };
    let mail = send(
        child.id,
        root,
        MailKind::Update,
        None,
        "I read the first fixture.",
    );
    let receipt = fixture.operation(writer, &mail).unwrap().outcome;
    let running = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(AgentActor::User, &change(&running, AgentState::Paused))
        .unwrap();

    let paused = fixture.store.get_agent(child.id).unwrap();
    assert!(matches!(
        fixture.operation(AgentActor::User, &change(&paused, AgentState::Pending)),
        Err(StoreError::Busy(_))
    ));
    // The pausing turn may finish a send it started, but starts no tool.
    let started = send(child.id, root, MailKind::Update, None, "Still reading.");
    fixture.operation(writer, &started).unwrap();
    assert_eq!(fixture.operation(writer, &mail).unwrap().outcome, receipt);
    let tool = CommandRequest::new(Command::PrepareTool {
        lease,
        id: ToolInvocationId::new(),
        call_id: "another-fixture".into(),
        name: "read".into(),
        arguments: serde_json::json!({"path": "/tmp/fixture"}),
        effect: EffectKind::ReadOnly,
    });
    assert!(matches!(
        fixture.store.execute(&tool, 2),
        Err(StoreError::Conflict(_))
    ));

    fixture
        .store
        .execute(
            &CommandRequest::new(Command::SetRunState {
                lease,
                state: RunState::Cancelled,
                reason: None,
            }),
            2,
        )
        .unwrap();
    fixture
        .operation(AgentActor::User, &change(&paused, AgentState::Pending))
        .unwrap();
    let pending = fixture.store.get_agent(child.id).unwrap();
    let new_lease = fixture.run_agent(&pending);
    assert_ne!(lease, new_lease);
    let late = send(child.id, root, MailKind::Result, None, "Late result.");
    assert!(matches!(
        fixture.operation(writer, &late),
        Err(StoreError::Conflict(_))
    ));
    // The child's two messages, and Quip's reports of the user's pause and
    // resume.
    assert_eq!(fixture.store.mailbox_cursor(root).unwrap().accepted, 4);
}

#[test]
fn goal_attempt_pins_child_and_cancelled_history_blocks_admission() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let goal = GoalId::new();
    let state = fixture
        .blobs
        .put(b"{}".as_slice(), GOAL_STATE_MEDIA_TYPE, 2)
        .unwrap();
    let detail = fixture
        .blobs
        .put(b"{}".as_slice(), GOAL_EVENT_MEDIA_TYPE, 2)
        .unwrap();
    let checkpoint = GoalCheckpoint {
        controller_revision: 1,
        status: GoalStatusKind::Running,
        wake_at: Some(2),
        attempt: None,
        state,
    };
    fixture
        .store
        .execute_goal_operation(&fixture.blobs, CommandId::new(), &"create", 2, |tx| {
            tx.create_goal(goal, root, GoalSlot::Active, checkpoint.clone())?;
            Ok(())
        })
        .unwrap();
    let lease = RunLease {
        run_id: RunId::new(),
        epoch: 1,
    };
    let branch = fixture.branch;
    let revision = fixture.store.get_goal(goal).unwrap().revision;
    let claimed_state = fixture
        .blobs
        .put(b"2".as_slice(), GOAL_STATE_MEDIA_TYPE, 1)
        .unwrap();
    fixture
        .store
        .execute_goal_operation(&fixture.blobs, CommandId::new(), &"claim", 2, |tx| {
            tx.execute_command(&CommandRequest::new(Command::BeginRun {
                id: lease.run_id,
                session_id: root,
                branch_id: branch,
            }))?;
            tx.checkpoint_goal(
                goal,
                revision,
                GoalCheckpoint {
                    controller_revision: 2,
                    state: claimed_state,
                    wake_at: None,
                    attempt: Some(GoalAttempt { item: 1, lease }),
                    status: GoalStatusKind::Running,
                },
                detail.clone(),
            )?;
            Ok(())
        })
        .unwrap();
    let actor = AgentActor::Session { id: root, lease };
    let operation = fixture.operation(actor, &child_request(root)).unwrap();
    let AgentCommandResult::Agent(child) = operation.outcome.result else {
        panic!("expected agent receipt");
    };
    assert_eq!(child.parent_goal, Some(goal));
    assert!(fixture.room(child.id) > 0);

    let revision = fixture.store.get_goal(goal).unwrap().revision;
    let cancelled_state = fixture
        .blobs
        .put(b"3".as_slice(), GOAL_STATE_MEDIA_TYPE, 1)
        .unwrap();
    fixture
        .store
        .execute_goal_operation(&fixture.blobs, CommandId::new(), &"cancel", 2, |tx| {
            tx.execute_command(&CommandRequest::new(Command::SetRunState {
                lease,
                state: RunState::Cancelled,
                reason: None,
            }))?;
            tx.checkpoint_goal(
                goal,
                revision,
                GoalCheckpoint {
                    controller_revision: 3,
                    state: cancelled_state,
                    status: GoalStatusKind::Cancelled,
                    wake_at: None,
                    attempt: None,
                },
                detail,
            )?;
            Ok(())
        })
        .unwrap();
    assert!(fixture.store.active_goal(root).unwrap().is_none());
    assert_eq!(fixture.room(child.id), 0);
    assert!(fixture.room(root) > 0);
    assert!(matches!(
        fixture.operation(AgentActor::Controller, &change(&child, AgentState::Running)),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(fixture.spawn(root).parent_goal, None);
}

fn run_state(fixture: &mut Fixture, lease: RunLease, state: RunState) {
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::SetRunState {
                lease,
                state,
                reason: None,
            }),
            9,
        )
        .unwrap();
}

fn tool_call(
    fixture: &mut Fixture,
    lease: RunLease,
    name: &str,
    arguments: serde_json::Value,
    effect: EffectKind,
) -> ToolInvocationId {
    let id = ToolInvocationId::new();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::PrepareTool {
                lease,
                id,
                call_id: id.to_string(),
                name: name.into(),
                arguments,
                effect,
            }),
            9,
        )
        .unwrap();
    fixture
        .store
        .execute(&CommandRequest::new(Command::StartTool { lease, id }), 9)
        .unwrap();
    id
}

fn settle_wait(fixture: &mut Fixture, lease: RunLease, id: ToolInvocationId) {
    settle_wait_call(fixture, lease, id);
    run_state(fixture, lease, RunState::Completed);
}

/// Settle the wait call and leave its run going.
fn settle_wait_call(fixture: &mut Fixture, lease: RunLease, id: ToolInvocationId) {
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::SettleTool {
                lease,
                id,
                outcome: ToolOutcome {
                    content: vec![ContentBlock::text("Waiting for the dependency.")],
                    is_error: false,
                    structured_content: serde_json::Value::Null,
                },
            }),
            10,
        )
        .unwrap();
}

fn consume_question(fixture: &mut Fixture, lease: RunLease, through: MailSequence) {
    let branch = fixture.store.get_branch(fixture.branch).unwrap();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::MarkMailDelivered {
                session_id: fixture.root,
                through,
            }),
            11,
        )
        .unwrap();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: fixture.root,
                branch_id: fixture.branch,
                expected_revision: branch.context_revision,
                id: NodeId::new(),
                payload: NodePayload::Message(Message::text(
                    Role::Assistant,
                    "I read the child's question.",
                )),
                lease: Some(lease),
                consume_mail: Some(MailConsumption {
                    expected_consumed: 0,
                    through,
                }),
            }),
            11,
        )
        .unwrap();
}

#[test]
fn owned_claim_recovers_the_same_run_and_refuses_unknown_effects() {
    let mut fixture = Fixture::new();
    assert!(fixture.store.agent_candidates(None, 10).unwrap().is_empty());
    assert_eq!(version(&fixture), 1);
    let child = fixture.spawn(fixture.root);
    assert_eq!(
        fixture.store.agent_candidates(None, 10).unwrap(),
        [child.id]
    );
    let first = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 5)
        .unwrap()
        .unwrap();
    assert_eq!(first.trigger, quip_store::AgentTurnTrigger::Initial);
    assert_eq!(first.run.branch_id, child.branch_id);
    assert!(
        fixture
            .store
            .read_branch(child.branch_id, None, 10)
            .unwrap()
            .is_empty()
    );
    assert!(
        fixture
            .store
            .claim_agent_turn(child.id, "fixture-qwen", 6)
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        fixture.store.settle_agent_turn(first.run.id, 3),
        Err(StoreError::Busy(_))
    ));
    fixture.reopen();
    fixture.store.recover_interrupted(7).unwrap();
    let resumed = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 8)
        .unwrap()
        .unwrap();
    assert_eq!(resumed.run.id, first.run.id);
    assert!(resumed.run.epoch > first.run.epoch);
    let started = tool_call(
        &mut fixture,
        resumed.run.lease(),
        "write",
        serde_json::json!({}),
        EffectKind::Mutating,
    );
    fixture.reopen();
    fixture.store.recover_interrupted(11).unwrap();
    assert_eq!(
        fixture.store.get_tool(started).unwrap().state,
        ToolState::OutcomeUnknown
    );
    assert!(
        fixture
            .store
            .claim_agent_turn(child.id, "fixture-qwen", 12)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fixture.store.unfinished_agent_turns(None, 10).unwrap()[0]
            .run
            .state,
        RunState::Blocked
    );

    let running = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(
            AgentActor::Controller,
            &change(&running, AgentState::Paused),
        )
        .unwrap();
    let paused = fixture.store.get_agent(child.id).unwrap();
    assert!(matches!(
        fixture.operation(AgentActor::User, &change(&paused, AgentState::Pending)),
        Err(StoreError::Conflict(_))
    ));
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::ReconcileTool {
                id: started,
                outcome: ToolOutcome {
                    content: vec![ContentBlock::text("Checked the fixture's write.")],
                    is_error: false,
                    structured_content: serde_json::Value::Null,
                },
            }),
            13,
        )
        .unwrap();
    assert!(
        fixture
            .store
            .claim_agent_turn(child.id, "fixture-qwen", 14)
            .unwrap()
            .is_none()
    );
    fixture
        .operation(AgentActor::User, &change(&paused, AgentState::Pending))
        .unwrap();
    let explicit = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 15)
        .unwrap()
        .unwrap();
    assert_eq!(explicit.run.id, first.run.id);
    assert!(explicit.run.epoch > resumed.run.epoch);
}

#[test]
fn parent_question_and_correlated_answer_resume_the_correct_session_after_restart() {
    use quip_store::AgentTurnTrigger;
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let parent_lease = fixture.run(root, fixture.branch);
    let wait = AgentWait::Child {
        agent_id: child.id,
        timeout_seconds: None,
    };
    let invocation = tool_call(
        &mut fixture,
        parent_lease,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::ReadOnly,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(parent_lease, invocation, &wait, 9)
            .unwrap()
    );
    settle_wait(&mut fixture, parent_lease, invocation);
    let claim = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 10)
        .unwrap()
        .unwrap();
    let child_lease = claim.run.lease();
    let question = send(
        child.id,
        root,
        MailKind::Question,
        None,
        "Which fixture should I read?",
    );
    let envelope = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: child.id,
                    lease: child_lease,
                },
                &question,
            )
            .unwrap(),
    );
    let wait = AgentWait::Answer {
        correlation_id: envelope.context.correlation_id,
        timeout_seconds: None,
    };
    let invocation = tool_call(
        &mut fixture,
        child_lease,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::ReadOnly,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(child_lease, invocation, &wait, 9)
            .unwrap()
    );
    settle_wait(&mut fixture, child_lease, invocation);
    let child_record = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(
            AgentActor::Controller,
            &change(&child_record, AgentState::Waiting),
        )
        .unwrap();
    fixture.store.settle_agent_turn(claim.run.id, 3).unwrap();
    fixture.reopen();
    assert!(
        fixture
            .store
            .claim_agent_turn(child.id, "fixture-qwen", 11)
            .unwrap()
            .is_none()
    );
    let parent = fixture
        .store
        .claim_agent_turn(root, "fixture-qwen", 12)
        .unwrap()
        .unwrap();
    assert_eq!(
        parent.trigger,
        AgentTurnTrigger::Mailbox {
            sequence: envelope.item.sequence,
            mail: Some(envelope.context.id),
        }
    );
    let lease = parent.run.lease();
    consume_question(&mut fixture, lease, envelope.item.sequence);
    let answer = send(
        root,
        child.id,
        MailKind::Answer,
        Some(envelope.context.id),
        "Read the first fixture.",
    );
    fixture
        .operation(AgentActor::Session { id: root, lease }, &answer)
        .unwrap();
    run_state(&mut fixture, lease, RunState::Completed);
    fixture.store.settle_agent_turn(parent.run.id, 3).unwrap();
    fixture.reopen();
    let resumed = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 13)
        .unwrap()
        .unwrap();
    assert_eq!(resumed.trigger, AgentTurnTrigger::WaitResolved { wait });
    assert_eq!(fixture.store.agent_wait(child.id).unwrap(), None);
    let resumed_invocation = tool_call(
        &mut fixture,
        resumed.run.lease(),
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::ReadOnly,
    );
    assert!(
        !fixture
            .store
            .register_agent_wait(resumed.run.lease(), resumed_invocation, &wait, 14)
            .unwrap()
    );
    assert!(
        fixture
            .store
            .claim_agent_turn(root, "fixture-qwen", 14)
            .unwrap()
            .is_none()
    );
    assert!(
        fixture
            .store
            .claim_agent_turn(child.id, "fixture-qwen", 14)
            .unwrap()
            .is_none()
    );
}

#[test]
fn answer_wait_is_always_admitted() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let root_lease = fixture.run(root, fixture.branch);
    let child_run = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 5)
        .unwrap()
        .unwrap()
        .run;
    let lease = child_run.lease();
    let question = send(
        child.id,
        root,
        MailKind::Question,
        None,
        "Which file should I open?",
    );
    let envelope = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: child.id,
                    lease,
                },
                &question,
            )
            .unwrap(),
    );
    consume_question(&mut fixture, root_lease, envelope.item.sequence);
    let root_wait = AgentWait::Child {
        agent_id: child.id,
        timeout_seconds: None,
    };
    let root_invocation = tool_call(
        &mut fixture,
        root_lease,
        "agent_wait",
        serde_json::to_value(root_wait).unwrap(),
        EffectKind::ReadOnly,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(root_lease, root_invocation, &root_wait, 9)
            .unwrap()
    );
    let child_wait = AgentWait::Answer {
        correlation_id: envelope.context.correlation_id,
        timeout_seconds: None,
    };
    let child_invocation = tool_call(
        &mut fixture,
        lease,
        "agent_wait",
        serde_json::to_value(child_wait).unwrap(),
        EffectKind::ReadOnly,
    );
    // The parent read the question and waits on the child, but the child's
    // answer wait is still admitted: the answer itself wakes the child, and
    // the parent's wait does not stop it from answering.
    assert!(
        fixture
            .store
            .register_agent_wait(lease, child_invocation, &child_wait, 9)
            .unwrap()
    );
    assert_eq!(fixture.store.agent_wait(root).unwrap(), Some(root_wait));
    assert_eq!(
        fixture.store.agent_wait(child.id).unwrap(),
        Some(child_wait)
    );
    assert!(matches!(
        fixture
            .store
            .register_agent_wait(root_lease, child_invocation, &child_wait, 9),
        Err(StoreError::Conflict(_))
    ));
}

#[test]
fn a_paused_ancestor_fences_a_child_and_terminal_status_wakes_a_wait_only_once() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let lease = fixture.run(root, fixture.branch);
    let wait = AgentWait::Child {
        agent_id: child.id,
        timeout_seconds: None,
    };
    let invocation = tool_call(
        &mut fixture,
        lease,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::ReadOnly,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(lease, invocation, &wait, 9)
            .unwrap()
    );
    fixture
        .store
        .execute(&CommandRequest::new(Command::RequestRunPause { lease }), 9)
        .unwrap();
    assert_eq!(fixture.room(root), 0);
    assert_eq!(fixture.room(child.id), 0);
    settle_wait(&mut fixture, lease, invocation);
    fixture.reopen();
    assert_eq!(fixture.room(root), 0);
    assert_eq!(fixture.room(child.id), 0);
    assert!(
        fixture
            .store
            .claim_agent_turn(child.id, "fixture-qwen", 11)
            .unwrap()
            .is_none()
    );
    fixture
        .operation(AgentActor::User, &change(&child, AgentState::Cancelled))
        .unwrap();
    assert!(fixture.store.agent_wait_is_ready(root).unwrap());
    assert!(
        fixture
            .store
            .claim_agent_turn(root, "fixture-qwen", 11)
            .unwrap()
            .is_none()
    );
    let paused = fixture.store.get_run(lease.run_id).unwrap();
    let receipt = fixture
        .store
        .execute(
            &CommandRequest::new(Command::ResumeRun {
                run_id: paused.id,
                expected_epoch: paused.epoch,
            }),
            11,
        )
        .unwrap();
    let CommandResult::Run(run) = receipt.result else {
        panic!("expected reopened parent executor");
    };
    run_state(&mut fixture, run.lease(), RunState::Completed);
    let wake = fixture
        .store
        .claim_agent_turn(root, "fixture-qwen", 12)
        .unwrap()
        .unwrap();
    assert_eq!(
        wake.trigger,
        quip_store::AgentTurnTrigger::WaitResolved { wait }
    );
    // The turn reads Quip's report of the cancellation.
    let branch = fixture.branch;
    consume(&mut fixture, root, branch, wake.run.lease(), 1);
    run_state(&mut fixture, wake.run.lease(), RunState::Completed);
    fixture.store.settle_agent_turn(wake.run.id, 3).unwrap();
    fixture.reopen();
    assert!(
        fixture
            .store
            .claim_agent_turn(root, "fixture-qwen", 13)
            .unwrap()
            .is_none()
    );
}

#[test]
fn restart_recovers_committed_coordinated_calls_without_redispatch() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let lease = fixture.run(root, fixture.branch);
    let actor = AgentActor::Session { id: root, lease };
    let spawn = tool_call(
        &mut fixture,
        lease,
        "agent_spawn",
        serde_json::json!({"name": "Reader", "workspace": "research", "objective": "Read the fixture."}),
        EffectKind::Mutating,
    );
    let child = SessionId(spawn.0);
    fixture
        .operation(
            actor,
            &AgentRequest {
                id: CommandId(spawn.0),
                command: AgentCommand::Spawn(Box::new(SpawnAgent {
                    effort: None,
                    reason: None,
                    context: None,
                    id: child,
                    parent_id: root,
                    branch_id: BranchId(spawn.0),
                    parent_goal: None,
                    name: "Reader".into(),
                    objective: "Read the fixture.".into(),
                    model: None,
                    permissions: RESEARCH,
                    workspace: AgentWorkspace::Research,
                })),
            },
        )
        .unwrap();
    let send = tool_call(
        &mut fixture,
        lease,
        "agent_send",
        serde_json::json!({"recipient": child, "kind": "update", "body": "Use fixture A."}),
        EffectKind::Mutating,
    );
    let follow_up = tool_call(
        &mut fixture,
        lease,
        "agent_follow_up",
        serde_json::json!({"agent_id": child, "objective": "Check fixture B as well."}),
        EffectKind::Mutating,
    );
    for (invocation, kind, body) in [
        (send, MailKind::Update, "Use fixture A."),
        (follow_up, MailKind::Redirect, "Check fixture B as well."),
    ] {
        fixture
            .operation(
                actor,
                &AgentRequest {
                    id: CommandId(invocation.0),
                    command: AgentCommand::SendMail(Box::new(AgentMail {
                        id: MailId(invocation.0),
                        from: root,
                        to: child,
                        reply_to: None,
                        kind,
                        body: body.into(),
                        attachments: Vec::new(),
                    })),
                },
            )
            .unwrap();
    }
    // The parent's reason for its pause is part of the intent the receipt
    // matches.
    let interrupt = tool_call(
        &mut fixture,
        lease,
        "agent_interrupt",
        serde_json::json!({"agent_id": child, "reason": "Wait for the schema."}),
        EffectKind::Mutating,
    );
    fixture
        .operation(
            actor,
            &AgentRequest {
                id: CommandId(interrupt.0),
                command: AgentCommand::Update {
                    id: child,
                    expected_revision: 1,
                    state: AgentState::Paused,
                    reason: Some("Wait for the schema.".into()),
                    result: None,
                },
            },
        )
        .unwrap();
    let dependency = AgentWait::Child {
        agent_id: child,
        timeout_seconds: None,
    };
    let wait = tool_call(
        &mut fixture,
        lease,
        "agent_wait",
        serde_json::to_value(dependency).unwrap(),
        EffectKind::Mutating,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(lease, wait, &dependency, 12)
            .unwrap()
    );

    fixture.reopen();
    let recovered = fixture.store.recover_interrupted(13).unwrap();
    assert_eq!(recovered[0].state, RunState::Interrupted);
    assert!(recovered[0].epoch > lease.epoch);
    for id in [spawn, send, follow_up, interrupt, wait] {
        let tool = fixture.store.get_tool(id).unwrap();
        assert_eq!(tool.state, ToolState::Settled);
        assert_eq!(tool.result_node_id, None);
        assert!(!tool.outcome.unwrap().is_error);
    }
    let outcome = fixture.store.get_tool(wait).unwrap().outcome.unwrap();
    assert_eq!(outcome.structured_content["agent_wait_registered"], true);
    assert_eq!(
        outcome.structured_content["dependency"],
        serde_json::to_value(dependency).unwrap()
    );
    assert_eq!(fixture.store.agent_wait(root).unwrap(), Some(dependency));
    assert_eq!(fixture.store.mailbox_cursor(child).unwrap().accepted, 2);
    let paused = fixture.store.get_agent(child).unwrap();
    assert_eq!(
        (paused.state, paused.reason.as_deref()),
        (AgentState::Paused, Some("Wait for the schema."))
    );
    let event = fixture.store.last_event_sequence().unwrap();
    assert!(fixture.store.recover_interrupted(14).unwrap().is_empty());
    assert_eq!(fixture.store.last_event_sequence().unwrap(), event);
}

#[test]
fn restart_requires_a_matching_executor_and_intent_even_when_the_receipt_id_matches() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root).id;
    let lease = fixture.run(root, fixture.branch);
    let correct = AgentActor::Session { id: root, lease };
    for (actor, body) in [
        (AgentActor::User, "Requested update."),
        (correct, "Different update."),
    ] {
        let id = tool_call(
            &mut fixture,
            lease,
            "agent_send",
            serde_json::json!({"recipient": child, "kind": "update", "body": "Requested update."}),
            EffectKind::Mutating,
        );
        fixture
            .operation(
                actor,
                &AgentRequest {
                    id: CommandId(id.0),
                    command: AgentCommand::SendMail(Box::new(AgentMail {
                        id: MailId(id.0),
                        from: root,
                        to: child,
                        reply_to: None,
                        kind: MailKind::Update,
                        body: body.into(),
                        attachments: Vec::new(),
                    })),
                },
            )
            .unwrap();
    }
    let spawn = tool_call(
        &mut fixture,
        lease,
        "agent_spawn",
        serde_json::json!({"name": "Reader", "workspace": "research", "objective": "Read the fixture."}),
        EffectKind::Mutating,
    );
    fixture
        .operation(
            AgentActor::User,
            &AgentRequest {
                id: CommandId(spawn.0),
                command: AgentCommand::Spawn(Box::new(SpawnAgent {
                    effort: None,
                    reason: None,
                    context: None,
                    id: SessionId(spawn.0),
                    parent_id: root,
                    branch_id: BranchId(spawn.0),
                    parent_goal: None,
                    name: "Reader".into(),
                    objective: "Read the fixture.".into(),
                    model: None,
                    permissions: RESEARCH,
                    workspace: AgentWorkspace::Research,
                })),
            },
        )
        .unwrap();

    fixture.reopen();
    assert_eq!(
        fixture.store.recover_interrupted(13).unwrap()[0].state,
        RunState::Blocked
    );
    let tools = fixture
        .store
        .list_run_tools(lease.run_id, None, 10)
        .unwrap();
    assert_eq!(tools.len(), 3);
    assert!(
        tools
            .iter()
            .all(|tool| tool.state == ToolState::OutcomeUnknown)
    );
    assert_eq!(fixture.store.mailbox_cursor(child).unwrap().accepted, 2);
}

#[test]
fn deleting_the_root_cancels_unfinished_agents_and_their_dormant_turns() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let pending = fixture.spawn(root);
    let asking = fixture.spawn(root);
    let asking_run = fixture
        .store
        .claim_agent_turn(asking.id, "fixture-qwen", 5)
        .unwrap()
        .unwrap()
        .run;
    let question = send(
        asking.id,
        root,
        MailKind::Question,
        None,
        "Which fixture should I read?",
    );
    accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: asking.id,
                    lease: asking_run.lease(),
                },
                &question,
            )
            .unwrap(),
    );
    let chat = fixture.store.get_session(root).unwrap();
    let request = CommandRequest::new(Command::ArchiveSession {
        session_id: root,
        expected_revision: chat.metadata_revision,
    });
    assert!(matches!(
        fixture.store.execute(&request, 6),
        Err(StoreError::Busy(message)) if message.contains("delegated agent")
    ));
    run_state(&mut fixture, asking_run.lease(), RunState::Interrupted);
    let mut candidates = fixture.store.agent_candidates(None, 10).unwrap();
    candidates.sort();
    let mut expected = vec![root, pending.id, asking.id];
    expected.sort();
    assert_eq!(candidates, expected);

    fixture.store.execute(&request, 7).unwrap();
    for id in [pending.id, asking.id] {
        let agent = fixture.store.get_agent(id).unwrap();
        assert_eq!(agent.state, AgentState::Cancelled);
        assert_eq!(agent.reason.as_deref(), Some("chat deleted"));
        assert!(fixture.store.get_session(id).unwrap().archived);
    }
    let run = fixture.store.get_run(asking_run.id).unwrap();
    assert_eq!(run.state, RunState::Cancelled);
    assert!(
        fixture
            .store
            .unfinished_agent_turns(None, 10)
            .unwrap()
            .is_empty()
    );
    // The root still has unread child mail, but deleted chats are never woken.
    assert!(fixture.store.agent_candidates(None, 10).unwrap().is_empty());
    assert!(
        fixture
            .store
            .claim_agent_turn(root, "fixture-qwen", 8)
            .unwrap()
            .is_none()
    );
}

#[test]
fn mailbox_limit_is_busy() {
    let mut fixture = Fixture::new();
    fixture.policy.max_pending_mail = NonZeroU16::new(2).unwrap();
    let root = fixture.root;
    let child = fixture.spawn(root);
    for body in ["First note.", "Second note."] {
        let note = send(root, child.id, MailKind::Update, None, body);
        accepted(fixture.operation(AgentActor::User, &note).unwrap());
    }
    let full = send(root, child.id, MailKind::Update, None, "Third note.");
    let error = fixture.operation(AgentActor::User, &full).unwrap_err();
    assert!(
        matches!(&error, StoreError::Busy(text) if text == "Not sent: Research child has 2 unread messages (limit 2). They are delivered at its next turn. Send again after it reads them."),
        "{error:?}"
    );
    // A refusal journals nothing, so the receipt lookup finds no effect.
    assert_eq!(
        fixture
            .store
            .replay_agent(full.id, &full.command, AgentActor::User)
            .unwrap(),
        None
    );
    assert_eq!(fixture.store.mailbox_cursor(child.id).unwrap().accepted, 2);
    // The root holds quiet copies of the notes the user sent as it. It reads
    // them at a turn that starts for another reason, so they do not count
    // toward the unread messages that refuse its child's mail.
    assert_eq!(fixture.store.mailbox_cursor(root).unwrap().accepted, 2);

    // A child is told about its own parent by role, not by chat name.
    let lease = fixture.run_agent(&child);
    let actor = AgentActor::Session {
        id: child.id,
        lease,
    };
    for body in ["Progress one.", "Progress two."] {
        accepted(
            fixture
                .operation(actor, &send(child.id, root, MailKind::Update, None, body))
                .unwrap(),
        );
    }
    let error = fixture
        .operation(
            actor,
            &send(child.id, root, MailKind::Update, None, "Progress three."),
        )
        .unwrap_err();
    assert!(
        matches!(&error, StoreError::Busy(text) if text.starts_with("Not sent: your parent has 2 unread messages (limit 2).")),
        "{error:?}"
    );
}

#[test]
fn mail_to_a_cancelled_agent_is_refused_with_text() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    // The refusal says when the agent was cancelled.
    fixture
        .store
        .execute_agent(
            &change(&child, AgentState::Cancelled),
            AgentActor::User,
            &fixture.policy,
            &fixture.blobs,
            1_796_825_045_123,
        )
        .unwrap();
    let error = fixture
        .operation(
            AgentActor::User,
            &send(root, child.id, MailKind::Update, None, "Are you there?"),
        )
        .unwrap_err();
    assert!(
        matches!(&error, StoreError::Conflict(text) if text == "Not sent: Research child was cancelled at 2026-12-09 14:04:05 UTC and cannot receive mail. Use agent_spawn for new work."),
        "{error:?}"
    );
}

const NOT_APPLIED: &str =
    "Not applied: Quip stopped before this call committed. Repeat it if it is still needed.";

fn settled_error(fixture: &Fixture, id: ToolInvocationId) -> String {
    let tool = fixture.store.get_tool(id).unwrap();
    assert_eq!(tool.state, ToolState::Settled, "{}", tool.name);
    let outcome = tool.outcome.unwrap();
    assert!(outcome.is_error, "{}", tool.name);
    let [ContentBlock::Text { text, .. }] = &outcome.content[..] else {
        panic!("expected one text block: {outcome:?}");
    };
    text.clone()
}

#[test]
fn coordination_call_without_receipt_is_settled_not_applied() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let lease = fixture.run(root, fixture.branch);
    // Each call started, but the daemon stopped before its command committed.
    let calls = [
        (
            "agent_send",
            serde_json::json!({"recipient": child.id, "kind": "update", "body": "Use fixture A."}),
        ),
        (
            "agent_follow_up",
            serde_json::json!({"agent_id": child.id, "objective": "Check fixture B."}),
        ),
        ("agent_interrupt", serde_json::json!({"agent_id": child.id})),
        (
            "agent_wait",
            serde_json::to_value(AgentWait::Child {
                agent_id: child.id,
                timeout_seconds: None,
            })
            .unwrap(),
        ),
        (
            "agent_spawn",
            serde_json::json!({"objective": "Read the fixture.", "workspace": "research"}),
        ),
        (
            "agent_spawn",
            serde_json::json!({"objective": "Edit in place.", "workspace": "shared"}),
        ),
    ]
    .map(|(name, arguments)| tool_call(&mut fixture, lease, name, arguments, EffectKind::Mutating));

    fixture.reopen();
    let recovered = fixture.store.recover_interrupted(13).unwrap();
    assert_eq!(recovered[0].state, RunState::Interrupted);
    for id in calls {
        assert_eq!(settled_error(&fixture, id), NOT_APPLIED);
    }
    assert!(
        !fixture
            .store
            .session_has_unknown_tool_effects(root)
            .unwrap()
    );
    assert_eq!(fixture.store.mailbox_cursor(child.id).unwrap().accepted, 0);
    assert_eq!(
        fixture.store.get_agent(child.id).unwrap().state,
        AgentState::Pending
    );
    assert_eq!(fixture.store.list_agents(root, None, 10).unwrap().len(), 1);
    assert_eq!(fixture.store.agent_wait(root).unwrap(), None);
}

#[test]
fn worktree_spawn_without_receipt_stays_unknown() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    fixture.spawn(root);
    let lease = fixture.run(root, fixture.branch);
    // The checkout may exist on disk although registration never committed,
    // and a spawn without a workspace may have defaulted to a worktree.
    let calls = [
        serde_json::json!({"objective": "Edit in isolation.", "workspace": "worktree"}),
        serde_json::json!({"objective": "Use the default workspace."}),
    ]
    .map(|arguments| {
        tool_call(
            &mut fixture,
            lease,
            "agent_spawn",
            arguments,
            EffectKind::Mutating,
        )
    });

    fixture.reopen();
    let recovered = fixture.store.recover_interrupted(13).unwrap();
    assert_eq!(recovered[0].state, RunState::Blocked);
    for id in calls {
        let tool = fixture.store.get_tool(id).unwrap();
        assert_eq!(tool.state, ToolState::OutcomeUnknown);
        assert_eq!(tool.outcome, None);
    }
}

#[test]
fn interrupted_read_only_tool_is_settled_not_unknown() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let lease = fixture.run(root, fixture.branch);
    let read = tool_call(
        &mut fixture,
        lease,
        "read",
        serde_json::json!({"path": "fixture.txt"}),
        EffectKind::ReadOnly,
    );

    fixture.reopen();
    let recovered = fixture.store.recover_interrupted(13).unwrap();
    assert_eq!(recovered[0].state, RunState::Interrupted);
    assert!(recovered[0].epoch > lease.epoch);
    assert_eq!(
        settled_error(&fixture, read),
        "Interrupted before it finished. It has no side effects; run it again if needed."
    );
    assert!(
        !fixture
            .store
            .session_has_unknown_tool_effects(root)
            .unwrap()
    );

    // A run stopped while a read runs settles it the same way.
    let run = fixture
        .store
        .execute(
            &CommandRequest::new(Command::ResumeRun {
                run_id: lease.run_id,
                expected_epoch: recovered[0].epoch,
            }),
            14,
        )
        .unwrap();
    let CommandResult::Run(run) = run.result else {
        panic!("expected resumed run");
    };
    let listing = tool_call(
        &mut fixture,
        run.lease(),
        "ls",
        serde_json::json!({}),
        EffectKind::ReadOnly,
    );
    run_state(&mut fixture, run.lease(), RunState::Blocked);
    assert_eq!(
        settled_error(&fixture, listing),
        "Interrupted before it finished. It has no side effects; run it again if needed."
    );
    assert!(
        !fixture
            .store
            .session_has_unknown_tool_effects(root)
            .unwrap()
    );
}

/// Finish the agent's turn as the scheduler does when it ends with an open
/// question: waiting for the answer, with no registered wait.
fn await_answer(fixture: &mut Fixture, agent: SessionId, run: &Run) {
    run_state(fixture, run.lease(), RunState::Completed);
    let current = fixture.store.get_agent(agent).unwrap();
    fixture
        .operation(
            AgentActor::Controller,
            &AgentRequest {
                id: CommandId::new(),
                command: AgentCommand::Update {
                    id: agent,
                    expected_revision: current.revision,
                    state: AgentState::Waiting,
                    reason: Some("awaiting answer".into()),
                    result: None,
                },
            },
        )
        .unwrap();
    fixture.store.settle_agent_turn(run.id, 3).unwrap();
}

fn candidates(fixture: &Fixture) -> Vec<SessionId> {
    fixture.store.agent_candidates(None, 32).unwrap()
}

#[test]
fn answer_wakes_an_idle_asker() {
    use quip_store::AgentTurnTrigger;
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let run = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 5)
        .unwrap()
        .unwrap()
        .run;
    let asker = AgentActor::Session {
        id: child.id,
        lease: run.lease(),
    };
    let question = accepted(
        fixture
            .operation(
                asker,
                &send(child.id, root, MailKind::Question, None, "Which file?"),
            )
            .unwrap(),
    );
    assert!(fixture.store.agent_awaits_answer(child.id).unwrap());
    await_answer(&mut fixture, child.id, &run);
    // Waiting for an answer that has not come is not a reason to run.
    assert!(!candidates(&fixture).contains(&child.id));
    assert!(
        fixture
            .store
            .claim_agent_turn(child.id, "fixture-qwen", 6)
            .unwrap()
            .is_none()
    );

    let answer = accepted(
        fixture
            .operation(
                AgentActor::User,
                &send(
                    root,
                    child.id,
                    MailKind::Answer,
                    Some(question.context.id),
                    "Open fixture.txt.",
                ),
            )
            .unwrap(),
    );
    assert!(!fixture.store.agent_awaits_answer(child.id).unwrap());
    assert!(candidates(&fixture).contains(&child.id));
    let woken = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 7)
        .unwrap()
        .unwrap();
    assert_eq!(
        woken.trigger,
        AgentTurnTrigger::Mailbox {
            sequence: answer.item.sequence,
            mail: Some(answer.context.id),
        }
    );
    assert_eq!(woken.agent.unwrap().state, AgentState::Running);

    // An idle root that asked is woken by the answer too, once it has read
    // the child's earlier question.
    let root_lease = fixture.run(root, fixture.branch);
    consume_question(&mut fixture, root_lease, question.item.sequence);
    run_state(&mut fixture, root_lease, RunState::Completed);
    assert!(!candidates(&fixture).contains(&root));
    let question = accepted(
        fixture
            .operation(
                AgentActor::User,
                &send(root, child.id, MailKind::Question, None, "Done yet?"),
            )
            .unwrap(),
    );
    let answer = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: child.id,
                    lease: woken.run.lease(),
                },
                &send(
                    child.id,
                    root,
                    MailKind::Answer,
                    Some(question.context.id),
                    "Nearly.",
                ),
            )
            .unwrap(),
    );
    assert!(candidates(&fixture).contains(&root));
    assert_eq!(
        fixture
            .store
            .claim_agent_turn(root, "fixture-qwen", 8)
            .unwrap()
            .unwrap()
            .trigger,
        AgentTurnTrigger::Mailbox {
            sequence: answer.item.sequence,
            mail: Some(answer.context.id),
        }
    );
}

#[test]
fn repeated_child_wait_yields_with_the_original_deadline_and_recovers_once() {
    let mut f = Fixture::new();
    let root = f.root;
    let child = f.spawn(root);
    let other = f.spawn(root);
    let lease = f.run(root, f.branch);
    let wait = AgentWait::Child {
        agent_id: child.id,
        timeout_seconds: Some(2),
    };
    let start = |f: &mut Fixture, target: AgentWait| {
        tool_call(
            f,
            lease,
            "agent_wait",
            serde_json::json!(target),
            EffectKind::ReadOnly,
        )
    };
    let first = start(&mut f, wait);
    assert!(f.store.register_agent_wait(lease, first, &wait, 9).unwrap());
    let retry = AgentWait::Child {
        agent_id: child.id,
        timeout_seconds: None,
    };
    let second = start(&mut f, retry);
    assert!(matches!(
        f.store.register_agent_wait(lease, second, &retry, 10),
        Err(StoreError::Conflict(_))
    ));
    settle_wait_call(&mut f, lease, first);
    let different = AgentWait::Child {
        agent_id: other.id,
        timeout_seconds: Some(2),
    };
    let unrelated = start(&mut f, different);
    let error = f
        .store
        .register_agent_wait(lease, unrelated, &different, 11)
        .unwrap_err();
    assert!(matches!(error, StoreError::Conflict(text) if text.contains(&child.id.to_string())));
    settle_wait_call(&mut f, lease, unrelated);
    assert_eq!(
        f.store
            .register_agent_wait_receipt(lease, second, &retry, 1009)
            .unwrap(),
        Some(wait)
    );
    assert_eq!(
        f.store.registered_agent_wait(lease, second).unwrap(),
        Some(true)
    );
    run_state(&mut f, lease, RunState::Interrupted);
    f.reopen();
    let recovered = f.store.get_tool(second).unwrap().outcome.unwrap();
    assert_eq!(recovered.structured_content["agent_wait_registered"], true);
    assert_eq!(
        recovered.structured_content["dependency"],
        serde_json::json!(wait)
    );
    assert_eq!(f.store.agent_wait(root).unwrap(), Some(wait));
    assert_eq!(f.store.send_due_agent_notices(2008).unwrap(), Some(2009));
    f.store.send_due_agent_notices(2009).unwrap();
    f.store.send_due_agent_notices(3009).unwrap();
    let mail = f.store.read_agent_inbox(root, 0, 10).unwrap();
    assert_eq!(mail.len(), 1);
    assert_eq!(
        mail[0].context.as_ref().unwrap().event,
        Some(MailEvent::WaitTimedOut { wait })
    );
}

#[test]
fn only_an_acknowledged_timeout_allows_a_fresh_deadline_in_the_same_run() {
    let mut f = Fixture::new();
    let root = f.root;
    let branch = f.branch;
    let child = f.spawn(root);
    let lease = f.run(root, branch);
    let wait = AgentWait::Child {
        agent_id: child.id,
        timeout_seconds: Some(1),
    };
    let start = |f: &mut Fixture| {
        tool_call(
            f,
            lease,
            "agent_wait",
            serde_json::json!(wait),
            EffectKind::ReadOnly,
        )
    };
    let first = start(&mut f);
    assert!(f.store.register_agent_wait(lease, first, &wait, 9).unwrap());
    settle_wait_call(&mut f, lease, first);
    f.store.send_due_agent_notices(1009).unwrap();
    let unread = start(&mut f);
    assert!(matches!(
        f.store.register_agent_wait(lease, unread, &wait, 1010),
        Err(StoreError::Conflict(_))
    ));
    settle_wait_call(&mut f, lease, unread);
    f.store.send_due_agent_notices(1011).unwrap();
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 1);
    consume(&mut f, root, branch, lease, 1);
    assert_eq!(f.store.agent_wait(root).unwrap(), None);
    let next = start(&mut f);
    assert!(
        f.store
            .register_agent_wait(lease, next, &wait, 1100)
            .unwrap()
    );
    settle_wait_call(&mut f, lease, next);
    assert_eq!(f.store.send_due_agent_notices(2099).unwrap(), Some(2100));
    f.store.send_due_agent_notices(2100).unwrap();
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 2);
}

#[test]
fn child_wait_is_admitted_while_the_question_is_unread() {
    for same_run in [true, false] {
        check_read_question_blocks_wait(same_run);
    }
}

fn check_read_question_blocks_wait(same_run: bool) {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let root_lease = fixture.run(root, fixture.branch);
    let run = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 5)
        .unwrap()
        .unwrap()
        .run;
    let question = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: child.id,
                    lease: run.lease(),
                },
                &send(child.id, root, MailKind::Question, None, "Which file?"),
            )
            .unwrap(),
    );
    await_answer(&mut fixture, child.id, &run);
    let wait = AgentWait::Child {
        agent_id: child.id,
        timeout_seconds: None,
    };
    // The unread question wakes the parent, so its wait cannot deadlock.
    let unread = tool_call(
        &mut fixture,
        root_lease,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::Mutating,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(root_lease, unread, &wait, 9)
            .unwrap()
    );
    assert_eq!(fixture.store.agent_wait(root).unwrap(), Some(wait));

    // Once the parent has read it, waiting on the child would never end.
    let root_lease = if same_run {
        settle_wait_call(&mut fixture, root_lease, unread);
        root_lease
    } else {
        settle_wait(&mut fixture, root_lease, unread);
        fixture.run(root, fixture.branch)
    };
    consume_question(&mut fixture, root_lease, question.item.sequence);
    let read = tool_call(
        &mut fixture,
        root_lease,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::Mutating,
    );
    let error = fixture
        .store
        .register_agent_wait(root_lease, read, &wait, 10)
        .unwrap_err();
    let id = question.context.id;
    let short = short_id(id);
    // The question and the child were made within the same minute, so the
    // first eight characters of their IDs, the time, are the same; the
    // short ID is the random end of the question's.
    assert!(
        !child.id.to_string().contains(&short),
        "{short} {}",
        child.id
    );
    assert!(
        matches!(&error, StoreError::Conflict(text) if *text == format!(
            "Not waiting: answer question {short} from Research child first. Research child is waiting for your answer, so waiting for it to finish would never end. Reply with agent_send {{\"recipient\": \"{}\", \"kind\": \"answer\", \"reply_to\": \"{id}\", \"body\": \"...\"}}.",
            child.id
        )),
        "{error:?}"
    );
}

/// The claim wakes an asker whose questions can no longer be answered. The
/// state is set directly: before finished agents answer mail, the scheduler
/// settles an agent whose question went to its own pending child as awaiting
/// delegated work, and an agent whose parent is terminal cannot run at all
/// (see the next test). Finished children that answer make this reachable.
#[test]
fn cancelled_recipient_ends_an_implicit_answer_wait() {
    use quip_store::AgentTurnTrigger;
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let run = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 5)
        .unwrap()
        .unwrap()
        .run;
    let actor = AgentActor::Session {
        id: child.id,
        lease: run.lease(),
    };
    let AgentCommandResult::Agent(grandchild) = fixture
        .operation(actor, &child_request(child.id))
        .unwrap()
        .outcome
        .result
    else {
        panic!("expected agent receipt");
    };
    let question = accepted(
        fixture
            .operation(
                actor,
                &send(
                    child.id,
                    grandchild.id,
                    MailKind::Question,
                    None,
                    "What does the fixture contain?",
                ),
            )
            .unwrap(),
    );
    await_answer(&mut fixture, child.id, &run);
    assert!(
        fixture
            .store
            .claim_agent_turn(child.id, "fixture-qwen", 6)
            .unwrap()
            .is_none()
    );

    fixture
        .operation(
            AgentActor::User,
            &change(&grandchild, AgentState::Cancelled),
        )
        .unwrap();
    assert!(!fixture.store.agent_awaits_answer(child.id).unwrap());
    assert!(candidates(&fixture).contains(&child.id));
    // Quip's reports of the cancellation and of the unread question wake it.
    let ended = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 7)
        .unwrap()
        .unwrap();
    assert!(matches!(
        ended.trigger,
        AgentTurnTrigger::Mailbox { sequence: 1, .. }
    ));
    let events = fixture
        .store
        .read_agent_inbox(child.id, 0, 10)
        .unwrap()
        .into_iter()
        .map(|item| item.context.unwrap().event.unwrap())
        .collect::<Vec<_>>();
    assert!(matches!(&events[0], MailEvent::Cancelled { .. }));
    assert!(
        matches!(&events[1], MailEvent::Undelivered { mail, .. } if *mail == [question.context.id])
    );
    // Without that mail, the ended wait wakes it.
    consume(
        &mut fixture,
        child.id,
        child.branch_id,
        ended.run.lease(),
        2,
    );
    await_answer(&mut fixture, child.id, &ended.run);
    let current = fixture.store.get_agent(child.id).unwrap();
    assert_eq!(current.reason.as_deref(), Some("awaiting answer"));
    let ended = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 8)
        .unwrap()
        .unwrap();
    assert_eq!(
        ended.trigger,
        AgentTurnTrigger::AnswerWaitEnded {
            questions: vec![question.context.id]
        }
    );
}

/// Read `session`'s unread mail through `through` in a turn of `lease`.
fn consume(
    fixture: &mut Fixture,
    session: SessionId,
    branch: BranchId,
    lease: RunLease,
    through: MailSequence,
) {
    let expected_consumed = fixture.store.mailbox_cursor(session).unwrap().consumed;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::MarkMailDelivered {
                session_id: session,
                through,
            }),
            11,
        )
        .unwrap();
    let revision = fixture.store.get_branch(branch).unwrap().context_revision;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: session,
                branch_id: branch,
                expected_revision: revision,
                id: NodeId::new(),
                payload: NodePayload::Message(Message::text(Role::Assistant, "I read the mail.")),
                lease: Some(lease),
                consume_mail: Some(MailConsumption {
                    expected_consumed,
                    through,
                }),
            }),
            11,
        )
        .unwrap();
}

/// A child asks the root and settles waiting for the answer.
fn child_awaiting_answer(fixture: &mut Fixture) -> (AgentRecord, AgentMailEnvelope) {
    let root = fixture.root;
    let child = fixture.spawn(root);
    let run = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 5)
        .unwrap()
        .unwrap()
        .run;
    let question = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: child.id,
                    lease: run.lease(),
                },
                &send(
                    child.id,
                    root,
                    MailKind::Question,
                    None,
                    "Keep the old API?",
                ),
            )
            .unwrap(),
    );
    await_answer(fixture, child.id, &run);
    (child, question)
}

#[test]
fn a_read_reply_in_any_form_ends_the_implicit_answer_wait() {
    use quip_store::AgentTurnTrigger;
    // Guidance typed into the child chat arrives as a redirect; a parent model
    // may also reply informally with an update, with or without reply_to.
    for (kind, reply_to) in [
        (MailKind::Redirect, false),
        (MailKind::Update, true),
        (MailKind::Update, false),
    ] {
        let mut fixture = Fixture::new();
        let root = fixture.root;
        let (child, question) = child_awaiting_answer(&mut fixture);
        let reply = accepted(
            fixture
                .operation(
                    AgentActor::User,
                    &send(
                        root,
                        child.id,
                        kind,
                        reply_to.then_some(question.context.id),
                        "Drop the old API and carry on.",
                    ),
                )
                .unwrap(),
        );
        // The reply wakes the asker, but its wait ends only once it reads it.
        assert!(candidates(&fixture).contains(&child.id), "{kind:?}");
        assert!(fixture.store.agent_awaits_answer(child.id).unwrap());
        let woken = fixture
            .store
            .claim_agent_turn(child.id, "fixture-qwen", 6)
            .unwrap()
            .unwrap();
        assert_eq!(
            woken.trigger,
            AgentTurnTrigger::Mailbox {
                sequence: reply.item.sequence,
                mail: Some(reply.context.id),
            },
            "{kind:?}"
        );
        consume(
            &mut fixture,
            child.id,
            child.branch_id,
            woken.run.lease(),
            reply.item.sequence,
        );
        assert!(
            !fixture.store.agent_awaits_answer(child.id).unwrap(),
            "{kind:?}"
        );
        // The question can still be answered formally.
        fixture
            .operation(
                AgentActor::User,
                &send(
                    root,
                    child.id,
                    MailKind::Answer,
                    Some(question.context.id),
                    "Drop it.",
                ),
            )
            .unwrap();
    }
}

#[test]
fn a_counter_question_or_earlier_mail_does_not_end_the_implicit_answer_wait() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    // An update the parent sent before the question is not a reply to it.
    let earlier = accepted(
        fixture
            .operation(
                AgentActor::User,
                &send(root, child.id, MailKind::Update, None, "Context first."),
            )
            .unwrap(),
    );
    let run = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 5)
        .unwrap()
        .unwrap()
        .run;
    let question = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: child.id,
                    lease: run.lease(),
                },
                &send(
                    child.id,
                    root,
                    MailKind::Question,
                    None,
                    "Keep the old API?",
                ),
            )
            .unwrap(),
    );
    consume(
        &mut fixture,
        child.id,
        child.branch_id,
        run.lease(),
        earlier.item.sequence,
    );
    assert!(fixture.store.agent_awaits_answer(child.id).unwrap());
    await_answer(&mut fixture, child.id, &run);

    // A clarifying question from the parent asks; it does not answer.
    let counter = accepted(
        fixture
            .operation(
                AgentActor::User,
                &send(
                    root,
                    child.id,
                    MailKind::Question,
                    Some(question.context.id),
                    "Who still calls it?",
                ),
            )
            .unwrap(),
    );
    let woken = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 6)
        .unwrap()
        .unwrap();
    consume(
        &mut fixture,
        child.id,
        child.branch_id,
        woken.run.lease(),
        counter.item.sequence,
    );
    assert!(fixture.store.agent_awaits_answer(child.id).unwrap());
}

#[test]
fn a_reply_to_an_idle_roots_question_wakes_it() {
    use quip_store::AgentTurnTrigger;
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let root_lease = fixture.run(root, fixture.branch);
    accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: root,
                    lease: root_lease,
                },
                &send(root, child.id, MailKind::Question, None, "How far along?"),
            )
            .unwrap(),
    );
    run_state(&mut fixture, root_lease, RunState::Completed);
    let child_run = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 6)
        .unwrap()
        .unwrap()
        .run;
    // Unrelated updates do not wake a root before B3, but a reply does.
    let progress = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: child.id,
                    lease: child_run.lease(),
                },
                &send(child.id, root, MailKind::Update, None, "Halfway done."),
            )
            .unwrap(),
    );
    assert!(candidates(&fixture).contains(&root));
    let woken = fixture
        .store
        .claim_agent_turn(root, "fixture-qwen", 7)
        .unwrap()
        .unwrap();
    assert_eq!(
        woken.trigger,
        AgentTurnTrigger::Mailbox {
            sequence: progress.item.sequence,
            mail: Some(progress.context.id),
        }
    );
    consume_question(&mut fixture, woken.run.lease(), progress.item.sequence);
    run_state(&mut fixture, woken.run.lease(), RunState::Completed);
    fixture.store.settle_agent_turn(woken.run.id, 3).unwrap();
    // Since waking mail, further updates wake it too.
    fixture
        .operation(
            AgentActor::Session {
                id: child.id,
                lease: child_run.lease(),
            },
            &send(child.id, root, MailKind::Update, None, "Nearly done."),
        )
        .unwrap();
    assert!(candidates(&fixture).contains(&root));
}

/// Set an agent to Waiting with a reason, as the scheduler does when its turn
/// ends, and settle that turn.
fn settle_waiting(fixture: &mut Fixture, agent: SessionId, run: &Run, reason: &str) {
    run_state(fixture, run.lease(), RunState::Completed);
    let current = fixture.store.get_agent(agent).unwrap();
    fixture
        .operation(
            AgentActor::Controller,
            &AgentRequest {
                id: CommandId::new(),
                command: AgentCommand::Update {
                    id: agent,
                    expected_revision: current.revision,
                    state: AgentState::Waiting,
                    reason: Some(reason.into()),
                    result: None,
                },
            },
        )
        .unwrap();
    fixture.store.settle_agent_turn(run.id, 3).unwrap();
}

/// The newest message in `session`'s mailbox: Quip's cycle notice about
/// `question`, numbered `notice`.
fn cycle_notice(
    fixture: &Fixture,
    session: SessionId,
    question: MailId,
    notice: u8,
) -> AgentInboxItem {
    let accepted = fixture.store.mailbox_cursor(session).unwrap().accepted;
    let item = fixture
        .store
        .read_agent_inbox(session, accepted - 1, 1)
        .unwrap()
        .pop()
        .unwrap();
    match &item.context.as_ref().unwrap().event {
        Some(MailEvent::Cycle {
            question: about,
            notice: number,
            ..
        }) => assert_eq!((*about, *number), (question, notice), "{item:?}"),
        other => panic!("expected a cycle notice, got {other:?}"),
    }
    item
}

/// The first cycle notice's text: what the recipient owes, why nothing else
/// would wake either side, and the call that answers.
fn first_notice(asker: &str, asker_id: SessionId, question: MailId) -> String {
    let short = short_id(question);
    format!(
        "Question {short} from {asker} is still unanswered. {asker} is waiting for your answer, and you are waiting for {asker}, so neither of you would run again. Reply with agent_send {{\"recipient\": \"{asker_id}\", \"kind\": \"answer\", \"reply_to\": \"{question}\", \"body\": \"...\"}}."
    )
}

/// Claim `session`'s turn for its newest mail, read everything, and settle
/// the turn as finished.
fn read_and_finish(fixture: &mut Fixture, session: SessionId, branch: BranchId, now: u64) {
    let claim = fixture
        .store
        .claim_agent_turn(session, "fixture-qwen", now)
        .unwrap()
        .unwrap();
    let accepted = fixture.store.mailbox_cursor(session).unwrap().accepted;
    assert!(matches!(
        claim.trigger,
        quip_store::AgentTurnTrigger::Mailbox { sequence, .. } if sequence == accepted
    ));
    consume(fixture, session, branch, claim.run.lease(), accepted);
    if fixture.store.get_agent(session).is_ok() {
        settle_waiting(fixture, session, &claim.run, "awaiting delegated work");
    } else {
        run_state(fixture, claim.run.lease(), RunState::Completed);
        fixture.store.settle_agent_turn(claim.run.id, now).unwrap();
    }
}

#[test]
fn a_parent_waiting_on_a_child_whose_question_it_read_gets_two_notices_then_the_user() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    // The parent waits on the child before the child asks anything.
    let root_lease = fixture.run(root, fixture.branch);
    let wait = AgentWait::Child {
        agent_id: child.id,
        timeout_seconds: None,
    };
    let invocation = tool_call(
        &mut fixture,
        root_lease,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::Mutating,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(root_lease, invocation, &wait, 9)
            .unwrap()
    );
    settle_wait(&mut fixture, root_lease, invocation);
    let child_run = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 10)
        .unwrap()
        .unwrap()
        .run;
    let question = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: child.id,
                    lease: child_run.lease(),
                },
                &send(
                    child.id,
                    root,
                    MailKind::Question,
                    None,
                    "Keep the old API?",
                ),
            )
            .unwrap(),
    );
    // The question wakes the parent, which reads it while the child is still
    // running and ends its turn without answering.
    let read = fixture
        .store
        .claim_agent_turn(root, "fixture-qwen", 11)
        .unwrap()
        .unwrap();
    consume_question(&mut fixture, read.run.lease(), question.item.sequence);
    run_state(&mut fixture, read.run.lease(), RunState::Completed);
    fixture.store.settle_agent_turn(read.run.id, 3).unwrap();
    assert!(!candidates(&fixture).contains(&root));

    // Once the child settles waiting for the answer, neither side would run,
    // so the parent gets a notice that wakes it.
    await_answer(&mut fixture, child.id, &child_run);
    assert!(!candidates(&fixture).contains(&root));
    assert_eq!(fixture.store.send_due_agent_notices(20_000).unwrap(), None);
    assert!(candidates(&fixture).contains(&root));
    assert!(!candidates(&fixture).contains(&child.id));
    let notice = cycle_notice(&fixture, root, question.context.id, 1);
    assert_eq!(
        notice.item.mail.body,
        first_notice("Research child", child.id, question.context.id)
    );
    assert_eq!(
        (notice.item.mail.from, notice.item.mail.to),
        (child.id, root)
    );
    // The wait on the child still holds. A second notice follows only once
    // the parent read the first and settled again without answering.
    assert_eq!(fixture.store.agent_wait(root).unwrap(), Some(wait));
    assert_eq!(fixture.store.send_due_agent_notices(21_000).unwrap(), None);
    let branch = fixture.branch;
    read_and_finish(&mut fixture, root, branch, 22_000);
    assert!(!candidates(&fixture).contains(&root));
    fixture.store.send_due_agent_notices(23_000).unwrap();
    let second = cycle_notice(&fixture, root, question.context.id, 2);
    assert!(
        second
            .item
            .mail
            .body
            .ends_with("Otherwise the user is told next."),
        "{second:?}"
    );
    read_and_finish(&mut fixture, root, branch, 24_000);
    // After two notices the user is told, without another turn.
    fixture.store.send_due_agent_notices(25_000).unwrap();
    let told = cycle_notice(&fixture, root, question.context.id, 3);
    assert!(told.context.as_ref().unwrap().quiet);
    assert_eq!((told.item.mail.from, told.item.mail.to), (root, root));
    assert!(!candidates(&fixture).contains(&root));
    let accepted = fixture.store.mailbox_cursor(root).unwrap().accepted;
    fixture.store.send_due_agent_notices(26_000).unwrap();
    fixture.reopen();
    fixture.store.send_due_agent_notices(27_000).unwrap();
    assert_eq!(
        fixture.store.mailbox_cursor(root).unwrap().accepted,
        accepted
    );
}

#[test]
fn a_middle_agent_that_does_not_answer_its_child_is_reported_to_its_parent() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let middle = fixture.spawn(root);
    let middle_run = fixture
        .store
        .claim_agent_turn(middle.id, "fixture-qwen", 5)
        .unwrap()
        .unwrap()
        .run;
    let AgentCommandResult::Agent(grandchild) = fixture
        .operation(
            AgentActor::Session {
                id: middle.id,
                lease: middle_run.lease(),
            },
            &child_request(middle.id),
        )
        .unwrap()
        .outcome
        .result
    else {
        panic!("expected agent receipt");
    };
    settle_waiting(
        &mut fixture,
        middle.id,
        &middle_run,
        "awaiting delegated work",
    );
    let grandchild_run = fixture
        .store
        .claim_agent_turn(grandchild.id, "fixture-qwen", 6)
        .unwrap()
        .unwrap()
        .run;
    let question = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: grandchild.id,
                    lease: grandchild_run.lease(),
                },
                &send(
                    grandchild.id,
                    middle.id,
                    MailKind::Question,
                    None,
                    "Which fixture?",
                ),
            )
            .unwrap(),
    );
    await_answer(&mut fixture, grandchild.id, &grandchild_run);
    // The middle agent reads the question and again waits for its child.
    let read = fixture
        .store
        .claim_agent_turn(middle.id, "fixture-qwen", 7)
        .unwrap()
        .unwrap();
    consume(
        &mut fixture,
        middle.id,
        middle.branch_id,
        read.run.lease(),
        question.item.sequence,
    );
    settle_waiting(
        &mut fixture,
        middle.id,
        &read.run,
        "awaiting delegated work",
    );
    for (notice, now) in [(1, 10_000), (2, 20_000)] {
        fixture.store.send_due_agent_notices(now).unwrap();
        cycle_notice(&fixture, middle.id, question.context.id, notice);
        assert!(candidates(&fixture).contains(&middle.id));
        read_and_finish(&mut fixture, middle.id, middle.branch_id, now + 1_000);
    }
    // The third notice goes to the middle agent's parent, from the middle
    // agent, and wakes it.
    fixture.store.send_due_agent_notices(30_000).unwrap();
    let told = cycle_notice(&fixture, root, question.context.id, 3);
    assert_eq!((told.item.mail.from, told.item.mail.to), (middle.id, root));
    assert!(!told.context.as_ref().unwrap().quiet);
    assert!(
        told.item.mail.body.contains("after two notices"),
        "{told:?}"
    );
    assert!(candidates(&fixture).contains(&root));
    assert!(!candidates(&fixture).contains(&middle.id));
}

#[test]
fn agents_waiting_for_each_others_answers_each_get_a_notice() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    // The parent asks and waits for the answer explicitly.
    let root_lease = fixture.run(root, fixture.branch);
    let question = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: root,
                    lease: root_lease,
                },
                &send(root, child.id, MailKind::Question, None, "How far along?"),
            )
            .unwrap(),
    );
    let wait = AgentWait::Answer {
        correlation_id: question.context.id,
        timeout_seconds: None,
    };
    let invocation = tool_call(
        &mut fixture,
        root_lease,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::Mutating,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(root_lease, invocation, &wait, 9)
            .unwrap()
    );
    settle_wait(&mut fixture, root_lease, invocation);
    // The child reads it and asks back instead of answering.
    let child_run = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 10)
        .unwrap()
        .unwrap()
        .run;
    consume(
        &mut fixture,
        child.id,
        child.branch_id,
        child_run.lease(),
        question.item.sequence,
    );
    let counter = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: child.id,
                    lease: child_run.lease(),
                },
                &send(child.id, root, MailKind::Question, None, "Along with what?"),
            )
            .unwrap(),
    );
    await_answer(&mut fixture, child.id, &child_run);
    // The parent reads the counter-question and does not answer it either.
    let read = fixture
        .store
        .claim_agent_turn(root, "fixture-qwen", 11)
        .unwrap()
        .unwrap();
    consume_question(&mut fixture, read.run.lease(), counter.item.sequence);
    run_state(&mut fixture, read.run.lease(), RunState::Completed);
    fixture.store.settle_agent_turn(read.run.id, 3).unwrap();

    assert!(!candidates(&fixture).contains(&root));
    fixture.store.send_due_agent_notices(12).unwrap();
    let both = candidates(&fixture);
    assert!(both.contains(&root) && both.contains(&child.id), "{both:?}");
    cycle_notice(&fixture, root, counter.context.id, 1);
    let notice = cycle_notice(&fixture, child.id, question.context.id, 1);
    assert_eq!(
        notice.item.mail.body,
        first_notice("Parent chat", root, question.context.id)
    );
}

#[test]
fn fencing_a_run_settles_its_coordination_calls_from_their_receipts() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let lease = fixture.run(root, fixture.branch);
    let sent = tool_call(
        &mut fixture,
        lease,
        "agent_send",
        serde_json::json!({"recipient": child.id, "kind": "update", "body": "Use fixture A."}),
        EffectKind::Mutating,
    );
    fixture
        .operation(
            AgentActor::Session { id: root, lease },
            &AgentRequest {
                id: CommandId(sent.0),
                command: AgentCommand::SendMail(Box::new(AgentMail {
                    id: MailId(sent.0),
                    from: root,
                    to: child.id,
                    reply_to: None,
                    kind: MailKind::Update,
                    body: "Use fixture A.".into(),
                    attachments: Vec::new(),
                })),
            },
        )
        .unwrap();
    let unsent = tool_call(
        &mut fixture,
        lease,
        "agent_send",
        serde_json::json!({"recipient": child.id, "kind": "update", "body": "Use fixture B."}),
        EffectKind::Mutating,
    );
    // The executor failed, or the run was paused or archived, before these
    // calls settled. The fence knows both outcomes, as a restart does.
    run_state(&mut fixture, lease, RunState::Interrupted);
    let tool = fixture.store.get_tool(sent).unwrap();
    assert_eq!(tool.state, ToolState::Settled);
    let outcome = tool.outcome.unwrap();
    assert!(!outcome.is_error);
    assert_eq!(
        outcome.structured_content[0]["id"],
        serde_json::to_value(MailId(sent.0)).unwrap()
    );
    assert_eq!(settled_error(&fixture, unsent), NOT_APPLIED);
    assert!(
        !fixture
            .store
            .session_has_unknown_tool_effects(root)
            .unwrap()
    );
    assert_eq!(fixture.store.mailbox_cursor(child.id).unwrap().accepted, 1);
}

#[test]
fn a_wait_that_resolved_at_once_recovers_as_not_waiting() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let run = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 5)
        .unwrap()
        .unwrap()
        .run;
    let lease = run.lease();
    let question = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: child.id,
                    lease,
                },
                &send(child.id, root, MailKind::Question, None, "Which file?"),
            )
            .unwrap(),
    );
    fixture
        .operation(
            AgentActor::User,
            &send(
                root,
                child.id,
                MailKind::Answer,
                Some(question.context.id),
                "fixture.txt",
            ),
        )
        .unwrap();
    let wait = AgentWait::Answer {
        correlation_id: question.context.id,
        timeout_seconds: None,
    };
    let invocation = tool_call(
        &mut fixture,
        lease,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::Mutating,
    );
    // The answer is already there, so the wait returns at once and registers
    // nothing. A lost reply still has a known result.
    assert!(
        !fixture
            .store
            .register_agent_wait(lease, invocation, &wait, 9)
            .unwrap()
    );
    assert_eq!(
        fixture
            .store
            .registered_agent_wait(lease, invocation)
            .unwrap(),
        Some(false)
    );

    fixture.reopen();
    fixture.store.recover_interrupted(13).unwrap();
    let tool = fixture.store.get_tool(invocation).unwrap();
    assert_eq!(tool.state, ToolState::Settled);
    let outcome = tool.outcome.unwrap();
    assert!(!outcome.is_error, "{outcome:?}");
    assert_eq!(
        outcome.structured_content,
        serde_json::json!({"waiting": false, "dependency": wait})
    );
}

fn read_answer_in_waiting_run() -> (Fixture, SessionId, RunLease, ToolInvocationId) {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let lease = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 5)
        .unwrap()
        .unwrap()
        .run
        .lease();
    let question = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: child.id,
                    lease,
                },
                &send(child.id, root, MailKind::Question, None, "Which file?"),
            )
            .unwrap(),
    );
    let wait = AgentWait::Answer {
        correlation_id: question.context.id,
        timeout_seconds: None,
    };
    let invocation = tool_call(
        &mut fixture,
        lease,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::Mutating,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(lease, invocation, &wait, 9)
            .unwrap()
    );
    settle_wait_call(&mut fixture, lease, invocation);
    let invocation = tool_call(
        &mut fixture,
        lease,
        "agent_wait",
        serde_json::json!(wait),
        EffectKind::ReadOnly,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(lease, invocation, &wait, 10)
            .unwrap()
    );
    settle_wait_call(&mut fixture, lease, invocation);
    let answer = accepted(
        fixture
            .operation(
                AgentActor::User,
                &send(
                    root,
                    child.id,
                    MailKind::Answer,
                    Some(question.context.id),
                    "fixture.txt",
                ),
            )
            .unwrap(),
    );
    // Unread, the answer resolves the wait and wakes the child.
    assert_eq!(fixture.store.agent_wait(child.id).unwrap(), Some(wait));
    assert!(fixture.store.agent_wake_pending(child.id).unwrap());
    // The same run reads it, as a continuation does.
    consume(
        &mut fixture,
        child.id,
        child.branch_id,
        lease,
        answer.item.sequence,
    );
    assert_eq!(fixture.store.agent_wait(child.id).unwrap(), None);
    assert!(!fixture.store.agent_wake_pending(child.id).unwrap());
    assert_eq!(
        fixture
            .store
            .registered_agent_wait(lease, invocation)
            .unwrap(),
        Some(false)
    );
    (fixture, child.id, lease, invocation)
}

/// A run that reads the answer to its answer wait before it ends has seen
/// everything the wait was for. The wait ends in the transaction that reads
/// the answer, so the finished run is not woken again with nothing to read.
#[test]
fn an_answer_wait_ends_when_its_run_reads_the_answer() {
    let (mut fixture, child, lease, _) = read_answer_in_waiting_run();
    run_state(&mut fixture, lease, RunState::Completed);
    fixture.store.settle_agent_turn(lease.run_id, 3).unwrap();
    assert!(!candidates(&fixture).contains(&child));
    assert!(
        fixture
            .store
            .claim_agent_turn(child, "fixture-qwen", 12)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_run_can_set_a_timer_after_reading_its_answer() {
    let (mut fixture, child, lease, previous) = read_answer_in_waiting_run();
    let timer = timers::arm(&mut fixture, lease, 20);
    assert_eq!(
        fixture.store.agent_wait(child).unwrap(),
        Some(AgentWait::Timer { timeout_seconds: 1 })
    );
    assert_eq!(
        fixture
            .store
            .registered_agent_wait(lease, previous)
            .unwrap(),
        Some(false)
    );
    assert_eq!(
        fixture.store.registered_agent_wait(lease, timer).unwrap(),
        Some(true)
    );
    run_state(&mut fixture, lease, RunState::Completed);
    fixture.store.settle_agent_turn(lease.run_id, 21).unwrap();
    assert_eq!(
        fixture.store.send_due_agent_notices(1019).unwrap(),
        Some(1020)
    );
    assert!(!candidates(&fixture).contains(&child));
    fixture.store.send_due_agent_notices(1020).unwrap();
    assert!(candidates(&fixture).contains(&child));
}

#[test]
fn an_answer_wait_on_a_question_that_replies_to_earlier_mail_is_admitted() {
    use quip_store::AgentTurnTrigger;
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let update = accepted(
        fixture
            .operation(
                AgentActor::User,
                &send(root, child.id, MailKind::Update, None, "Use the new API."),
            )
            .unwrap(),
    );
    let run = fixture
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 5)
        .unwrap()
        .unwrap()
        .run;
    let lease = run.lease();
    consume(
        &mut fixture,
        child.id,
        child.branch_id,
        lease,
        update.item.sequence,
    );
    // The question replies to the update, so it shares the update's
    // correlation; the wait names the question itself.
    let question = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: child.id,
                    lease,
                },
                &send(
                    child.id,
                    root,
                    MailKind::Question,
                    Some(update.context.id),
                    "Including the tests?",
                ),
            )
            .unwrap(),
    );
    assert_eq!(question.context.correlation_id, update.context.id);
    let wrong = AgentWait::Answer {
        correlation_id: update.context.id,
        timeout_seconds: None,
    };
    let refused = tool_call(
        &mut fixture,
        lease,
        "agent_wait",
        serde_json::to_value(wrong).unwrap(),
        EffectKind::Mutating,
    );
    let error = fixture
        .store
        .register_agent_wait(lease, refused, &wrong, 9)
        .unwrap_err();
    let short = short_id(update.context.id);
    assert!(
        matches!(&error, StoreError::Invalid(text) if *text == format!(
            "Not waiting: {short} is not a question you sent. Your open questions: {}.",
            question.context.id
        )),
        "{error:?}"
    );
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::SettleTool {
                lease,
                id: refused,
                outcome: ToolOutcome {
                    content: vec![ContentBlock::text("refused")],
                    is_error: true,
                    structured_content: serde_json::Value::Null,
                },
            }),
            9,
        )
        .unwrap();

    let wait = AgentWait::Answer {
        correlation_id: question.context.id,
        timeout_seconds: None,
    };
    let invocation = tool_call(
        &mut fixture,
        lease,
        "agent_wait",
        serde_json::to_value(wait).unwrap(),
        EffectKind::Mutating,
    );
    assert!(
        fixture
            .store
            .register_agent_wait(lease, invocation, &wait, 10)
            .unwrap()
    );
    settle_wait(&mut fixture, lease, invocation);
    let current = fixture.store.get_agent(child.id).unwrap();
    fixture
        .operation(
            AgentActor::Controller,
            &change(&current, AgentState::Waiting),
        )
        .unwrap();
    fixture.store.settle_agent_turn(run.id, 3).unwrap();
    assert!(!candidates(&fixture).contains(&child.id));

    fixture
        .operation(
            AgentActor::User,
            &send(
                root,
                child.id,
                MailKind::Answer,
                Some(question.context.id),
                "Yes, the tests too.",
            ),
        )
        .unwrap();
    assert!(candidates(&fixture).contains(&child.id));
    assert_eq!(
        fixture
            .store
            .claim_agent_turn(child.id, "fixture-qwen", 11)
            .unwrap()
            .unwrap()
            .trigger,
        AgentTurnTrigger::WaitResolved { wait }
    );
}

/// Failure ends the outstanding question. The descendant cannot start
/// under a terminal parent, but it learns that the wait ended once the
/// parent has a new assignment.
#[test]
fn an_asker_under_a_failed_parent_does_not_revive_an_old_question() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let middle = fixture.spawn(root);
    let middle_run = fixture
        .store
        .claim_agent_turn(middle.id, "fixture-qwen", 5)
        .unwrap()
        .unwrap()
        .run;
    let AgentCommandResult::Agent(grandchild) = fixture
        .operation(
            AgentActor::Session {
                id: middle.id,
                lease: middle_run.lease(),
            },
            &child_request(middle.id),
        )
        .unwrap()
        .outcome
        .result
    else {
        panic!("expected agent receipt");
    };
    settle_waiting(
        &mut fixture,
        middle.id,
        &middle_run,
        "awaiting delegated work",
    );
    let asker_run = fixture
        .store
        .claim_agent_turn(grandchild.id, "fixture-qwen", 6)
        .unwrap()
        .unwrap()
        .run;
    let question = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: grandchild.id,
                    lease: asker_run.lease(),
                },
                &send(
                    grandchild.id,
                    middle.id,
                    MailKind::Question,
                    None,
                    "Which fixture?",
                ),
            )
            .unwrap(),
    )
    .context
    .id;
    await_answer(&mut fixture, grandchild.id, &asker_run);
    // The middle agent's next turn fails.
    let failed_run = fixture
        .store
        .claim_agent_turn(middle.id, "fixture-qwen", 7)
        .unwrap()
        .unwrap()
        .run;
    run_state(&mut fixture, failed_run.lease(), RunState::Interrupted);
    let running = fixture.store.get_agent(middle.id).unwrap();
    fixture
        .operation(
            AgentActor::Controller,
            &change(&running, AgentState::Failed),
        )
        .unwrap();
    fixture.store.settle_agent_turn(failed_run.id, 3).unwrap();

    assert!(!fixture.store.agent_awaits_answer(grandchild.id).unwrap());
    assert!(
        fixture
            .store
            .claim_agent_turn(middle.id, "fixture-qwen", 8)
            .unwrap()
            .is_none()
    );
    assert!(
        fixture
            .store
            .claim_agent_turn(grandchild.id, "fixture-qwen", 8)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fixture
            .store
            .get_agent(grandchild.id)
            .unwrap()
            .reason
            .as_deref(),
        Some("awaiting answer")
    );

    // Once the failed run is resolved (here directly; resuming or settling a
    // failed child's run is later work), the root reopens the middle agent.
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::SetRunState {
                lease: fixture.store.get_run(failed_run.id).unwrap().lease(),
                state: RunState::Cancelled,
                reason: None,
            }),
            9,
        )
        .unwrap();
    fixture
        .operation(
            AgentActor::User,
            &send(
                root,
                middle.id,
                MailKind::Redirect,
                None,
                "Try the new fixture.",
            ),
        )
        .unwrap();
    assert_eq!(
        fixture.store.get_agent(middle.id).unwrap().state,
        AgentState::Pending
    );
    assert!(!fixture.store.agent_awaits_answer(grandchild.id).unwrap());
    fixture.reopen();
    assert!(candidates(&fixture).contains(&grandchild.id));
    let continued = fixture
        .store
        .claim_agent_turn(grandchild.id, "fixture-qwen", 10)
        .unwrap()
        .expect("the old wait ended");
    assert_eq!(
        continued.trigger,
        quip_store::AgentTurnTrigger::AnswerWaitEnded {
            questions: vec![question],
        }
    );
}

#[test]
fn final_boundary_with_unconsumed_mail_continues_the_run() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let root_lease = fixture.run(root, fixture.branch);
    let child_lease = fixture.run_agent(&child);
    let actor = AgentActor::Session {
        id: child.id,
        lease: child_lease,
    };
    // The update arrives while the parent writes its final response.
    fixture
        .operation(actor, &send(child.id, root, MailKind::Update, None, "late"))
        .unwrap();
    let advance = fixture.store.advance_input(root_lease, true, 7).unwrap();
    assert!(matches!(advance, InputAdvance::Mail), "{advance:?}");
    let run = fixture.store.get_run(root_lease.run_id).unwrap();
    assert_eq!(run.state, RunState::Running);
    let cursor = fixture.store.mailbox_cursor(root).unwrap();
    assert_eq!((cursor.accepted, cursor.consumed), (1, 0));
    // A pause still ends the run, and the mail waits for the turn that
    // resumes it.
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::RequestRunPause { lease: root_lease }),
            8,
        )
        .unwrap();
    let advance = fixture.store.advance_input(root_lease, true, 9).unwrap();
    assert!(
        matches!(advance, InputAdvance::Finished(ref run) if run.state == RunState::Paused),
        "{advance:?}"
    );
    let cursor = fixture.store.mailbox_cursor(root).unwrap();
    assert_eq!((cursor.accepted, cursor.consumed), (1, 0));
}

#[test]
fn final_boundary_check_is_atomic() {
    let mut fixture = Fixture::new();
    let mut sender = Store::open(&fixture.path).unwrap();
    for iteration in 0..1000 {
        // A fresh parent each time keeps every mailbox below its limit.
        let root = SessionId::new();
        let branch = BranchId::new();
        fixture
            .store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: root,
                    branch_id: branch,
                    parent_id: None,
                    cwd: "/tmp".into(),
                    name: "Racing parent".into(),
                    environment: Some(fixture.environment),
                    tools: None,
                }),
                3,
            )
            .unwrap();
        let child = fixture.spawn(root);
        let root_lease = fixture.run(root, branch);
        let child_lease = fixture.run_agent(&child);
        let actor = AgentActor::Session {
            id: child.id,
            lease: child_lease,
        };
        // A question, because it wakes an idle parent; an update does not.
        let question = send(child.id, root, MailKind::Question, None, "Which file?");
        let barrier = std::sync::Barrier::new(2);
        let (policy, blobs) = (&fixture.policy, &fixture.blobs);
        let advance = std::thread::scope(|scope| {
            let sent = scope.spawn(|| {
                barrier.wait();
                sender.execute_agent(&question, actor, policy, blobs, 4)
            });
            barrier.wait();
            // Sweep the head start the send gets, so both orders occur.
            std::thread::sleep(std::time::Duration::from_micros(iteration % 50 * 4));
            let advance = fixture.store.advance_input(root_lease, true, 4);
            sent.join().unwrap().unwrap();
            advance.unwrap()
        });
        let cursor = fixture.store.mailbox_cursor(root).unwrap();
        assert_eq!((cursor.accepted, cursor.consumed), (1, 0), "{iteration}");
        let wake = fixture
            .store
            .claim_agent_turn(root, "fixture-qwen", 5)
            .unwrap();
        match advance {
            // The question committed first: this run reads it.
            InputAdvance::Mail => {
                let run = fixture.store.get_run(root_lease.run_id).unwrap();
                assert_eq!(run.state, RunState::Running, "{iteration}");
                assert!(wake.is_none(), "{iteration}");
            }
            // The run ended first: the question wakes the idle parent.
            InputAdvance::Finished(run) => {
                assert_eq!(run.state, RunState::Completed, "{iteration}");
                assert!(wake.is_some(), "{iteration}");
            }
            other => panic!("iteration {iteration}: {other:?}"),
        }
    }
}

#[test]
fn result_mail_reports_only_on_the_current_assignment() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let spawned = fixture.spawn(root);
    assert!(spawned.assignment_event > 0);
    let lease = fixture.run_agent(&spawned);
    let actor = AgentActor::Session {
        id: spawned.id,
        lease,
    };
    for body in ["First report.", "Corrected report."] {
        fixture
            .operation(actor, &send(spawned.id, root, MailKind::Result, None, body))
            .unwrap();
    }
    let latest = |fixture: &Fixture| {
        let child = fixture.store.get_agent(spawned.id).unwrap();
        let mail = fixture
            .store
            .latest_result_mail(child.id, child.assignment_event)
            .unwrap();
        (child, mail.map(|mail| mail.body))
    };
    assert_eq!(latest(&fixture).1.as_deref(), Some("Corrected report."));
    run_state(&mut fixture, lease, RunState::Completed);
    let running = fixture.store.get_agent(spawned.id).unwrap();
    fixture
        .operation(
            AgentActor::Controller,
            &change(&running, AgentState::Complete),
        )
        .unwrap();
    // A redirect reopens the child for a new assignment.
    fixture
        .operation(
            AgentActor::User,
            &send(root, spawned.id, MailKind::Redirect, None, "Check B too."),
        )
        .unwrap();
    let (reopened, mail) = latest(&fixture);
    assert_eq!(reopened.state, AgentState::Pending);
    assert!(reopened.assignment_event > spawned.assignment_event);
    assert_eq!(reopened.objective, "Check B too.");
    fixture.reopen();
    assert_eq!(latest(&fixture).0.objective, "Check B too.");
    assert_eq!(mail, None);
}

#[test]
fn reading_a_redirect_starts_a_new_assignment() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let spawned = fixture.spawn(root);
    let lease = fixture.run_agent(&spawned);
    let actor = AgentActor::Session {
        id: spawned.id,
        lease,
    };
    let latest = |fixture: &Fixture| {
        let child = fixture.store.get_agent(spawned.id).unwrap();
        let mail = fixture
            .store
            .latest_result_mail(child.id, child.assignment_event)
            .unwrap();
        (child, mail.map(|mail| mail.body))
    };
    fixture
        .operation(
            actor,
            &send(spawned.id, root, MailKind::Result, None, "A is 1."),
        )
        .unwrap();
    fixture
        .operation(
            AgentActor::User,
            &send(
                root,
                spawned.id,
                MailKind::Redirect,
                None,
                "First redirect.",
            ),
        )
        .unwrap();
    let redirect = accepted(
        fixture
            .operation(
                AgentActor::User,
                &send(
                    root,
                    spawned.id,
                    MailKind::Redirect,
                    None,
                    "Check B instead.",
                ),
            )
            .unwrap(),
    );
    // Result mail sent before the child reads the redirect still reports on
    // the assignment it was working on.
    fixture
        .operation(
            actor,
            &send(spawned.id, root, MailKind::Result, None, "A is 2."),
        )
        .unwrap();
    let (running, mail) = latest(&fixture);
    assert_eq!(running.state, AgentState::Running);
    assert_eq!(mail.as_deref(), Some("A is 2."));
    consume(
        &mut fixture,
        spawned.id,
        spawned.branch_id,
        lease,
        redirect.item.sequence,
    );
    let (redirected, mail) = latest(&fixture);
    assert_eq!(redirected.state, AgentState::Running);
    assert!(redirected.assignment_event > running.assignment_event);
    assert_eq!(running.objective, spawned.objective);
    assert_eq!(redirected.objective, "Check B instead.");
    assert_eq!(mail, None);
    fixture
        .operation(
            actor,
            &send(spawned.id, root, MailKind::Result, None, "B is 3."),
        )
        .unwrap();
    assert_eq!(latest(&fixture).1.as_deref(), Some("B is 3."));
}

/// A model's `agent_send` call and the question it sends share one ID, so a
/// reply names the node that recorded the call's result.
#[test]
fn a_reply_names_where_its_question_was_asked() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let lease = fixture.run_agent(&child);
    let invocation = tool_call(
        &mut fixture,
        lease,
        "agent_send",
        serde_json::json!({"recipient": root, "kind": "question", "body": "Keep the API?"}),
        EffectKind::Mutating,
    );
    let mut question = send(child.id, root, MailKind::Question, None, "Keep the API?");
    let AgentCommand::SendMail(mail) = &mut question.command else {
        unreachable!()
    };
    mail.id = MailId(invocation.0);
    let question = accepted(
        fixture
            .operation(
                AgentActor::Session {
                    id: child.id,
                    lease,
                },
                &question,
            )
            .unwrap(),
    );
    let asked = NodeId::new();
    let revision = fixture
        .store
        .get_branch(child.branch_id)
        .unwrap()
        .context_revision;
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::SettleToolAndAppend {
                lease,
                id: invocation,
                outcome: ToolOutcome {
                    content: vec![ContentBlock::text("Sent.")],
                    is_error: false,
                    structured_content: serde_json::Value::Null,
                },
                expected_revision: revision,
                node_id: asked,
            }),
            10,
        )
        .unwrap();
    for (kind, reply_to) in [
        (MailKind::Update, None),
        (MailKind::Answer, Some(question.context.id)),
    ] {
        let reply = accepted(
            fixture
                .operation(
                    AgentActor::User,
                    &send(root, child.id, kind, reply_to, "Keep it."),
                )
                .unwrap(),
        );
        assert_eq!(
            fixture.store.replied_questions(reply.context.id).unwrap(),
            [Some(asked)],
            "{kind:?}"
        );
    }
}

#[test]
fn replies_to_an_open_question_name_it() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let child = fixture.spawn(root);
    let lease = fixture.run_agent(&child);
    let actor = AgentActor::Session {
        id: child.id,
        lease,
    };
    let parent_sends = |fixture: &mut Fixture, kind, reply_to| {
        let mail = accepted(
            fixture
                .operation(
                    AgentActor::User,
                    &send(root, child.id, kind, reply_to, "note"),
                )
                .unwrap(),
        );
        fixture.store.replied_questions(mail.context.id).unwrap()
    };
    // Nothing is open before the child asks.
    assert!(parent_sends(&mut fixture, MailKind::Update, None).is_empty());
    let question = accepted(
        fixture
            .operation(
                actor,
                &send(child.id, root, MailKind::Question, None, "Keep the API?"),
            )
            .unwrap(),
    );
    // A further question leaves it open; the first update replies to it. No
    // agent_send call of the child's sent it, so where it was asked is
    // unknown.
    assert!(parent_sends(&mut fixture, MailKind::Question, None).is_empty());
    assert_eq!(parent_sends(&mut fixture, MailKind::Update, None), [None]);
    assert!(parent_sends(&mut fixture, MailKind::Update, None).is_empty());
    // An answer replies to the question it names, whatever came between.
    let answer = parent_sends(&mut fixture, MailKind::Answer, Some(question.context.id));
    assert_eq!(answer, [None]);
}

#[test]
fn consistency_validates_agent_receipt_identity_and_inclusive_bounds() {
    let mut fixture = Fixture::new();
    fixture.spawn(fixture.root);
    fixture.store.check_consistency().unwrap();
    let db = rusqlite::Connection::open(&fixture.path).unwrap();
    let original: String = db
        .query_row("SELECT outcome FROM agent_commands", [], |row| row.get(0))
        .unwrap();
    for (field, value) in [
        ("command_id", serde_json::json!(CommandId::new())),
        ("first_event", serde_json::json!(0)),
        ("first_event", serde_json::json!(10000)),
        ("last_event", serde_json::json!(10000)),
    ] {
        let mut changed: serde_json::Value = serde_json::from_str(&original).unwrap();
        changed[field] = value;
        assert_eq!(
            db.execute(
                "UPDATE agent_commands SET outcome=?1",
                [changed.to_string()]
            )
            .unwrap(),
            1
        );
        assert!(matches!(
            fixture.store.check_consistency(),
            Err(StoreError::Corrupt(reason)) if reason.contains("agent receipt")
        ));
    }
}

#[test]
fn consistency_checks_historical_agent_and_mail_targets() {
    for (kind, path, replacement) in [
        (
            "agent",
            "$.result.data.id",
            serde_json::json!(SessionId::new()),
        ),
        (
            "mail",
            "$.result.data.context.id",
            serde_json::json!(MailId::new()),
        ),
        (
            "mail",
            "$.result.data.context.sent_from",
            serde_json::json!({"answer_run": RunId::new(), "chain": 1}),
        ),
    ] {
        let mut fixture = Fixture::new();
        let root = fixture.root;
        let child = fixture.spawn(root);
        let request = send(root, child.id, MailKind::Update, None, "private fixture");
        fixture.operation(AgentActor::User, &request).unwrap();
        fixture.store.check_consistency().unwrap();
        let db = rusqlite::Connection::open(&fixture.path).unwrap();
        assert_eq!(
            db.execute(
                "UPDATE agent_commands SET outcome=json_set(outcome, ?1, json(?2))
             WHERE json_extract(outcome, '$.result.kind')=?3",
                rusqlite::params![path, replacement.to_string(), kind],
            )
            .unwrap(),
            1
        );
        assert!(matches!(
            fixture.store.check_consistency(),
            Err(StoreError::Corrupt(reason)) if reason == "agent receipt references a missing record"
        ));
    }
}
