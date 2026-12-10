use quip_store::{
    AgentActor, AgentExecution, AgentPolicy, BlobStore, CommandDisposition, GOAL_EVENT_MEDIA_TYPE,
    GOAL_STATE_MEDIA_TYPE, Store, StoreError,
};
use quip_types::*;
use std::{fs::Permissions, num::NonZeroU16, os::unix::fs::PermissionsExt, path::PathBuf};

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

fn child_request(parent: SessionId) -> AgentRequest {
    AgentRequest {
        id: CommandId::new(),
        command: AgentCommand::Spawn(Box::new(SpawnAgent {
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
    assert_eq!(version(&fixture), 4);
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
    let event = &fixture
        .store
        .read_events(complete.outcome.last_event - 1, 1)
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
    let late = send(child.id, root, MailKind::Result, None, "Late result.");
    assert!(matches!(
        fixture.operation(writer, &late),
        Err(StoreError::Conflict(_))
    ));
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
    assert!(matches!(
        fixture.operation(writer, &late),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(fixture.store.mailbox_cursor(root).unwrap().accepted, 1);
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
    run_state(fixture, lease, RunState::Completed);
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
        fixture.store.settle_agent_turn(first.run.id),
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
    let wait = AgentWait::Child { agent_id: child.id };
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
    fixture.store.settle_agent_turn(claim.run.id).unwrap();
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
            sequence: envelope.item.sequence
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
    fixture.store.settle_agent_turn(parent.run.id).unwrap();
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
fn a_wait_cycle_with_no_unread_question_is_rejected() {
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
    let root_wait = AgentWait::Child { agent_id: child.id };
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
    };
    let child_invocation = tool_call(
        &mut fixture,
        lease,
        "agent_wait",
        serde_json::to_value(child_wait).unwrap(),
        EffectKind::ReadOnly,
    );
    assert!(
        matches!(fixture.store.register_agent_wait(lease, child_invocation, &child_wait, 9),
        Err(StoreError::Conflict(reason)) if reason.contains("dependency cycle"))
    );
    assert_eq!(fixture.store.agent_wait(root).unwrap(), Some(root_wait));
    assert_eq!(fixture.store.agent_wait(child.id).unwrap(), None);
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
    let wait = AgentWait::Child { agent_id: child.id };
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
    settle_wait(&mut fixture, lease, invocation);
    fixture.reopen();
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
    run_state(&mut fixture, wake.run.lease(), RunState::Completed);
    fixture.store.settle_agent_turn(wake.run.id).unwrap();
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
    let interrupt = tool_call(
        &mut fixture,
        lease,
        "agent_interrupt",
        serde_json::json!({"agent_id": child}),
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
                    reason: Some("requested pause".into()),
                    result: None,
                },
            },
        )
        .unwrap();
    let dependency = AgentWait::Child { agent_id: child };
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
    assert_eq!(
        fixture.store.get_agent(child).unwrap().state,
        AgentState::Paused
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
