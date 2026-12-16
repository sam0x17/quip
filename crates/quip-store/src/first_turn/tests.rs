use crate::*;
use quip_types::fault::{Action, Errno, FaultPlan};
use std::sync::Arc;

fn request() -> FirstTurnRequest {
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    FirstTurnRequest {
        draft: SessionId::new(),
        creation: CommandId::new(),
        create: Command::CreateSession {
            id: session_id,
            branch_id,
            parent_id: None,
            cwd: "/project".into(),
            name: "Named".into(),
            environment: Some(EnvironmentId::new()),
            tools: Some(ToolFlags {
                no_mcp: true,
                ..Default::default()
            }),
        },
        preferences: ChatModelPreferences {
            revision: 7,
            model: Some("chosen".into()),
            ..Default::default()
        },
        trust: FirstTurnTrust {
            prompt: None,
            root: "/project".into(),
            manifest_digest: "digest".into(),
            session_grant: None,
            effective_trusted: false,
            folder: FolderDecision {
                trusted: false,
                source: DecisionSource::Undecided,
            },
            policy: DefaultProjectTrust::Ask,
        },
        turn: CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id,
            branch_id,
            expected_revision: 0,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, "first prompt"),
            from_queue: None,
            supersede: None,
        }),
    }
}

fn message(first: &mut FirstTurnRequest) -> &mut Message {
    let Command::BeginTurn { message, .. } = &mut first.turn.command else {
        unreachable!()
    };
    message
}

fn check_rows(store: &Store, count: u32) {
    for table in [
        "sessions",
        "branches",
        "mailbox_cursors",
        "commands",
        "runs",
        "nodes",
    ] {
        let sql = format!("SELECT count(*) FROM {table}");
        let rows: u32 = store.connection.query_row(&sql, [], |r| r.get(0)).unwrap();
        assert_eq!(rows, count, "{table}");
    }
    assert_eq!(store.last_event_sequence().unwrap(), u64::from(count) * 5);
}

#[test]
fn commit_faults_leave_either_no_chat_or_the_complete_first_turn_after_reopen() {
    for side in ["before", "after"] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("journal");
        let mut store = Store::open(&db).unwrap();
        let version = schema::version(&store.connection).unwrap();
        let mut first = request();
        let guard = FaultPlan::new()
            .at(
                &format!("journal.commit.{side}/first_turn"),
                Action::Error(Errno::Eio),
            )
            .scoped(&db)
            .install();
        assert!(matches!(
            store.start_first_turn(&first, 1),
            Err(StoreError::Io(_))
        ));
        assert_eq!(guard.hits(&format!("journal.commit.{side}")), 1);
        drop(guard);
        drop(store);

        let mut store = Store::open(&db).unwrap();
        if side == "before" {
            check_rows(&store, 0);
            assert_eq!(schema::version(&store.connection).unwrap(), version);
            assert_eq!(store.replay_first_turn(&first).unwrap(), None);
            assert_eq!(
                store.start_first_turn(&first, 2).unwrap().disposition,
                CommandDisposition::Applied
            );
        }
        check_rows(&store, 1);
        let saved = store.replay_first_turn(&first).unwrap().unwrap();
        assert_eq!(saved.command_id, first.turn.id);
        assert_eq!((saved.first_event, saved.last_event), (1, 5));
        let CommandResult::Run(run) = &saved.result else {
            panic!("expected a run")
        };
        let Command::BeginTurn {
            id,
            session_id,
            branch_id,
            user_node_id,
            ref message,
            ..
        } = first.turn.command
        else {
            unreachable!()
        };
        assert_eq!(
            (run.id, run.session_id, run.branch_id),
            (id, session_id, branch_id)
        );
        assert_eq!(store.get_run(id).unwrap(), *run);
        let session = store.get_session(session_id).unwrap();
        assert_eq!(session.name, "Named");
        assert_eq!(session.active_branch, branch_id);
        assert!(session.environment.is_some());
        assert!(store.chat_tool_flags(session_id).unwrap().flags.no_mcp);
        let preferences = store.chat_model_preferences(session_id).unwrap();
        assert_eq!(preferences.model, first.preferences.model);
        assert_eq!(preferences.revision, 1);
        let branch = store.get_branch(branch_id).unwrap();
        assert_eq!(
            (branch.head, branch.context_revision),
            (Some(user_node_id), 1)
        );
        let nodes = store.read_branch(branch_id, None, 2).unwrap();
        assert_eq!(nodes[0].payload, NodePayload::Message(message.clone()));
        let events = store.read_events(0, 10).unwrap();
        assert_eq!(events[0].event, Event::SessionCreated(session));
        assert!(matches!(events[1].event, Event::BranchCreated(_)));
        assert_eq!(events[2].event, Event::RunChanged(run.clone()));
        assert!(matches!(events[3].event, Event::NodeAppended { .. }));
        assert_eq!(events[4].event, Event::ChatModelsChanged { preferences });

        first.turn.step_ms = Some(42);
        let retry = store.start_first_turn(&first, 3).unwrap();
        assert_eq!(retry.disposition, CommandDisposition::Replayed);
        assert_eq!(retry.outcome, saved);
        check_rows(&store, 1);
    }
}

#[test]
fn receipt_covers_the_draft_setup_and_prompt_and_excludes_ordinary_commands() {
    let mut store = Store::in_memory().unwrap();
    let first = request();
    store.start_first_turn(&first, 1).unwrap();
    assert!(matches!(
        store.replay_command(&first.turn),
        Err(StoreError::Conflict(_))
    ));
    assert!(matches!(
        store.execute(&first.turn, 2),
        Err(StoreError::Conflict(_))
    ));
    let mut conflict = |edit: fn(&mut FirstTurnRequest)| {
        let mut changed = first.clone();
        edit(&mut changed);
        assert!(matches!(
            store.replay_first_turn(&changed),
            Err(StoreError::Conflict(_))
        ));
        assert!(matches!(
            store.start_first_turn(&changed, 2),
            Err(StoreError::Conflict(_))
        ));
    };
    conflict(|f| f.draft = SessionId::new());
    conflict(|f| f.creation = CommandId::new());
    conflict(|f| f.preferences.revision += 1);
    conflict(|f| f.preferences.model = None);
    conflict(|f| f.trust.session_grant = Some(false));
    conflict(|f| f.trust.manifest_digest.push('!'));
    conflict(|f| {
        if let Command::CreateSession { environment, .. } = &mut f.create {
            *environment = Some(EnvironmentId::new());
        }
    });
    conflict(|f| {
        if let Command::BeginTurn { session_id, .. } = &mut f.turn.command {
            *session_id = SessionId::new();
        }
    });
    conflict(|f| *message(f) = Message::text(Role::User, "changed"));
    check_rows(&store, 1);
}

#[test]
fn a_competing_create_cannot_be_used_as_the_first_turn_target() {
    let mut store = Store::in_memory().unwrap();
    let first = request();
    let existing = CommandRequest::new(first.create.clone());
    store.execute(&existing, 1).unwrap();
    let before = store.last_event_sequence().unwrap();
    assert!(matches!(
        store.start_first_turn(&first, 2),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(store.last_event_sequence().unwrap(), before);
    assert_eq!(store.replay_first_turn(&first).unwrap(), None);
}

#[test]
fn rejects_invalid_setup_and_rolls_back_creation_on_an_invalid_turn() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("journal");
    let mut store = Store::open(&db).unwrap();
    let version = schema::version(&store.connection).unwrap();
    let mut reject = |edit: fn(&mut FirstTurnRequest)| {
        let mut first = request();
        edit(&mut first);
        assert!(matches!(
            store.start_first_turn(&first, 1),
            Err(StoreError::Invalid(_))
        ));
        check_rows(&store, 0);
        assert_eq!(schema::version(&store.connection).unwrap(), version);
    };
    reject(|f| f.create = f.turn.command.clone());
    reject(|f| f.turn.command = f.create.clone());
    reject(|f| {
        if let Command::CreateSession { id, .. } = f.create {
            f.draft = id;
        }
    });
    reject(|f| {
        if let Command::CreateSession { parent_id, .. } = &mut f.create {
            *parent_id = Some(f.draft);
        }
    });
    reject(|f| {
        if let Command::CreateSession { environment, .. } = &mut f.create {
            *environment = None;
        }
    });
    reject(|f| {
        if let Command::BeginTurn { branch_id, .. } = &mut f.turn.command {
            *branch_id = BranchId::new();
        }
    });
    reject(|f| {
        if let Command::BeginTurn {
            expected_revision, ..
        } = &mut f.turn.command
        {
            *expected_revision = 1;
        }
    });
    reject(|f| {
        if let Command::BeginTurn { from_queue, .. } = &mut f.turn.command {
            *from_queue = Some(QueuedDraftId {
                goal_id: GoalId::new(),
                input_id: NodeId::new(),
            });
        }
    });
    reject(|f| {
        if let Command::BeginTurn { supersede, .. } = &mut f.turn.command {
            *supersede = Some(RunLease {
                run_id: RunId::new(),
                epoch: 1,
            });
        }
    });
    reject(|f| message(f).content.clear());
    reject(|f| *message(f) = Message::text(Role::User, "  \n "));
    // Normal BeginTurn validation runs after creation, before any backup.
    reject(|f| message(f).role = Role::Assistant);
    drop(store);
    let reopened = Store::open(&db).unwrap();
    check_rows(&reopened, 0);
    assert!(!fs::read_dir(dir.path()).unwrap().any(|file| {
        file.unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".pre-v")
    }));
}

#[test]
fn default_choices_take_no_schema_step_even_after_changes_on_the_draft() {
    let mut store = Store::in_memory().unwrap();
    let version = schema::version(&store.connection).unwrap();
    let mut first = request();
    first.preferences.model = None;
    let Command::CreateSession {
        id, ref mut tools, ..
    } = first.create
    else {
        unreachable!()
    };
    *tools = None;
    let saved = store.start_first_turn(&first, 1).unwrap().outcome;
    assert_eq!((saved.first_event, saved.last_event), (1, 4));
    assert_eq!(schema::version(&store.connection).unwrap(), version);
    assert_eq!(
        store.chat_model_preferences(id).unwrap(),
        ChatModelPreferences::default()
    );
}

#[test]
fn uploads_must_be_in_the_destination_only_on_initial_acceptance() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let db = state.join("journal");
    let mut store = Store::open(&db).unwrap();
    let mut first = request();
    let draft = Arc::new(BlobStore::in_memory());
    let disk = Arc::new(BlobStore::open(state.join("blobs")).unwrap());
    let image = &b"\x89PNG\r\n\x1a\n"[..];
    let source = draft.put(image, "image/png", 8).unwrap();
    message(&mut first).content = vec![ContentBlock::Image { source }];
    for blobs in [draft, disk.clone()] {
        store.set_queue_blobs(blobs);
        assert!(matches!(
            store.start_first_turn(&first, 1),
            Err(StoreError::Invalid(_))
        ));
        check_rows(&store, 0);
    }
    disk.put(image, "image/png", 8).unwrap();
    store.start_first_turn(&first, 2).unwrap();
    drop(store);
    let mut store = Store::open(&db).unwrap();
    let replay = store.start_first_turn(&first, 3).unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    check_rows(&store, 1);
}

#[test]
fn a_text_upload_preview_cannot_turn_a_blank_body_into_a_prompt() {
    let mut store = Store::in_memory().unwrap();
    let mut first = request();
    let uploads = Arc::new(BlobStore::in_memory());
    store.set_queue_blobs(uploads.clone());
    let file = |text: &str| {
        InputAttachment {
            label: "notes".into(),
            source: uploads.put(text.as_bytes(), "text/plain", 64).unwrap(),
        }
        .block()
    };
    message(&mut first).content = vec![file("   ")];
    assert!(matches!(
        store.start_first_turn(&first, 1),
        Err(StoreError::Invalid(_))
    ));
    check_rows(&store, 0);
    message(&mut first).content = vec![file("notes from the meeting")];
    store.start_first_turn(&first, 2).unwrap();
    check_rows(&store, 1);
}

#[test]
fn a_pending_grant_reserves_its_unused_id_across_rollback_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal");
    let first = request();
    let Command::CreateSession { id, .. } = first.create else {
        unreachable!()
    };
    let mut store = Store::open(&path).unwrap();
    store.reserve_first_id(id).unwrap();
    let fault = FaultPlan::new()
        .at(
            "journal.commit.before/first_turn",
            Action::Error(Errno::Eio),
        )
        .scoped(&path)
        .install();
    assert!(matches!(
        store.start_first_turn(&first, 1),
        Err(StoreError::Io(_))
    ));
    drop(fault);
    drop(store);
    let mut store = Store::open(&path).unwrap();
    check_rows(&store, 0);
    let competing = CommandRequest::new(first.create.clone());
    assert!(matches!(
        store.execute(&competing, 2),
        Err(StoreError::Conflict(_))
    ));
    // A fresh first send rechecks the separate grant store. Only it can
    // replace the marker with an accepted turn in one transaction.
    store.reserve_first_id(id).unwrap();
    store.start_first_turn(&first, 3).unwrap();
    super::check_destination(&store.connection, id).unwrap();
    assert!(store.reserve_first_id(id).is_err());
    check_rows(&store, 1);
}

fn first_shell() -> FirstTurnRequest<UserShellRequest> {
    let first = request();
    let Command::BeginTurn {
        session_id,
        branch_id,
        ..
    } = first.turn.command
    else {
        unreachable!()
    };
    FirstTurnRequest {
        draft: first.draft,
        creation: first.creation,
        create: first.create,
        preferences: first.preferences,
        trust: first.trust,
        turn: UserShellRequest {
            id: CommandId::new(),
            session_id,
            branch_id,
            command: "echo hello".into(),
            exclude_from_context: true,
        },
    }
}

#[test]
fn first_shell_saves_only_an_accepted_intent_and_replays_the_current_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("journal");
    let mut store = Store::open(&db).unwrap();
    let first = first_shell();
    let mut empty = first.clone();
    empty.turn.command.clear();
    assert!(matches!(
        store.start_first_shell(&empty, 1),
        Err(StoreError::Invalid(_))
    ));
    check_rows(&store, 0);
    let (mut record, disposition) = store.start_first_shell(&first, 2).unwrap();
    assert_eq!(disposition, CommandDisposition::Applied);
    assert_eq!(record.request, first.turn);
    assert_eq!(record.status, UserShellStatus::Running);
    assert!(!store.start_user_shell(&first.turn, 3).unwrap());
    let mut changed = first.clone();
    changed.trust.manifest_digest.push('x');
    assert!(matches!(
        store.start_first_shell(&changed, 3),
        Err(StoreError::Conflict(_))
    ));
    record.status = UserShellStatus::Completed { exit_code: 0 };
    record.output = "hello".into();
    record.printed_bytes = Some(5);
    store.finish_user_shell(&record, 4).unwrap();
    drop(store);
    let mut store = Store::open(&db).unwrap();
    let before = store.last_event_sequence().unwrap();
    let (replayed, disposition) = store.start_first_shell(&first, 5).unwrap();
    assert_eq!(disposition, CommandDisposition::Replayed);
    assert_eq!(replayed, record);
    assert_eq!(store.last_event_sequence().unwrap(), before);
}

#[test]
fn first_shell_before_and_after_commit_failures_are_distinguishable_after_restart() {
    for side in ["before", "after"] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("journal");
        let first = first_shell();
        let mut store = Store::open(&db).unwrap();
        let fault = FaultPlan::new()
            .at(
                &format!("journal.commit.{side}/first_shell"),
                Action::Error(Errno::Eio),
            )
            .scoped(&db)
            .install();
        assert!(store.start_first_shell(&first, 1).is_err());
        drop((store, fault));
        let store = Store::open(&db).unwrap();
        let record = store.replay_first_shell(&first).unwrap();
        assert_eq!(record.is_some(), side == "after");
        assert_eq!(
            store.get_session(first.turn.session_id).is_ok(),
            record.is_some()
        );
        assert_eq!(
            store
                .inspect_user_shell(first.turn.scope(), first.turn.id)
                .unwrap(),
            record
        );
    }
}
