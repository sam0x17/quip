use super::*;
use quip_types::fault::{Action, Errno, FaultPlan};
use std::{fs, os::unix::fs::PermissionsExt};

fn journal() -> (tempfile::TempDir, BlobStore, Store) {
    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let blobs = BlobStore::open(dir.path().join("blobs")).unwrap();
    let store = Store::open(dir.path().join("journal")).unwrap();
    (dir, blobs, store)
}

fn backups(dir: &tempfile::TempDir) -> usize {
    fs::read_dir(dir.path())
        .unwrap()
        .filter(|item| {
            item.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".pre-v")
        })
        .count()
}

fn request(queue: bool, model: bool, tools: bool) -> FirstTurnRequest<GoalRequest> {
    let session_id = SessionId::new();
    let spec = GoalSpec {
        objective: "Check this project.".into(),
        criteria: vec!["Exercise the public API.".into()],
    };
    FirstTurnRequest {
        draft: SessionId::new(),
        creation: CommandId::new(),
        create: Command::CreateSession {
            id: session_id,
            branch_id: BranchId::new(),
            parent_id: None,
            environment: Some(EnvironmentId::new()),
            cwd: "/project".into(),
            name: "Project".into(),
            tools: tools.then(|| ToolFlags {
                no_mcp: true,
                ..Default::default()
            }),
        },
        preferences: ChatModelPreferences {
            revision: 6,
            model: model.then(|| "chosen".into()),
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
        turn: GoalRequest {
            session_id,
            id: CommandId::new(),
            command: if queue {
                GoalUserCommand::Queue { spec }
            } else {
                GoalUserCommand::Create { spec }
            },
        },
    }
}

#[test]
fn first_goal_upgrades_a_disk_journal_once_and_leaves_the_objective_to_the_scheduler() {
    for (queue, model, tools) in [
        (false, false, false),
        (false, true, false),
        (true, false, true),
        (true, true, true),
    ] {
        let (dir, blobs, mut store) = journal();
        let first = request(queue, model, tools);
        let id = first.turn.session_id;
        let goal = GoalId(first.turn.id.0);
        let saved = apply_first(&mut store, &blobs, &first, 5).unwrap();
        assert_eq!(saved.disposition, CommandDisposition::Applied);
        assert_eq!(saved.outcome.command_id, first.turn.id);
        assert_eq!(saved.outcome.first_event, 1);
        assert_eq!(
            saved.outcome.last_event,
            store.last_event_sequence().unwrap()
        );
        assert_eq!(backups(&dir), 1);
        drop(store);

        let mut store = Store::open(dir.path().join("journal")).unwrap();
        let session = store.get_session(id).unwrap();
        assert_eq!(session.name, "Project");
        assert_eq!(store.chat_tool_flags(id).unwrap().flags.no_mcp, tools);
        let preferences = store.chat_model_preferences(id).unwrap();
        assert_eq!(preferences.model, first.preferences.model);
        assert_eq!(preferences.revision, u64::from(model));
        let active = store.active_goal(id).unwrap().unwrap();
        assert_eq!(active.id, goal);
        assert_eq!(active.revision, if queue { 2 } else { 1 });
        assert_eq!(store.next_queued_goal(id).unwrap(), None);
        assert_eq!(store.next_goal_wake().unwrap(), Some(5));
        assert_eq!(store.active_run(id).unwrap(), None);
        assert_eq!(store.get_branch(session.active_branch).unwrap().head, None);
        let events = store.read_events(0, 10).unwrap();
        assert!(matches!(events[0].event, Event::SessionCreated(_)));
        assert!(
            matches!(&events.last().unwrap().event, Event::GoalChanged(change) if change.goal == active)
        );

        let (run, _, _) = claim(&mut store, &blobs, &active).unwrap().unwrap();
        let nodes = store.read_branch(session.active_branch, None, 5).unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(
            nodes[0].payload,
            NodePayload::Message(Message::text(Role::User, "Check this project."))
        );
        let before = store.last_event_sequence().unwrap();
        assert_eq!(replay_first(&store, &first).unwrap(), Some(saved.outcome));
        let again = apply_first(&mut store, &blobs, &first, 8).unwrap();
        assert_eq!(again.disposition, CommandDisposition::Replayed);
        assert_eq!(again.outcome, saved.outcome);
        assert_eq!(store.last_event_sequence().unwrap(), before);
        assert_eq!(store.active_run(id).unwrap(), Some(run));
    }
}

#[test]
fn first_goal_rejects_a_changed_intent_and_plain_goal_replay() {
    let (_dir, blobs, mut store) = journal();
    let first = request(false, true, true);
    apply_first(&mut store, &blobs, &first, 5).unwrap();
    let before = store.last_event_sequence().unwrap();
    assert!(matches!(
        apply(&mut store, &blobs, &first.turn, true),
        Err(StoreError::Conflict(_))
    ));
    let mut conflict = |edit: fn(&mut FirstTurnRequest<GoalRequest>)| {
        let mut changed = first.clone();
        edit(&mut changed);
        assert!(matches!(
            replay_first(&store, &changed),
            Err(StoreError::Conflict(_))
        ));
        assert!(matches!(
            apply_first(&mut store, &blobs, &changed, 10),
            Err(StoreError::Conflict(_))
        ));
    };
    conflict(|f| f.creation = CommandId::new());
    conflict(|f| f.draft = SessionId::new());
    conflict(|f| f.trust.session_grant = Some(true));
    conflict(|f| f.preferences.revision += 1);
    conflict(|f| f.turn.session_id = SessionId::new());
    conflict(|f| {
        if let Command::CreateSession { tools, .. } = &mut f.create {
            *tools = None;
        }
    });
    conflict(|f| {
        if let GoalUserCommand::Create { spec } = &mut f.turn.command {
            spec.criteria.clear();
        }
    });
    conflict(|f| {
        if let GoalUserCommand::Create { spec } = &f.turn.command {
            f.turn.command = GoalUserCommand::Queue { spec: spec.clone() };
        }
    });
    assert_eq!(store.last_event_sequence().unwrap(), before);
}

#[test]
fn first_goal_refusal_rolls_back_the_new_root_and_keeps_the_id_reserved() {
    let (dir, blobs, mut store) = journal();
    let first = request(false, true, true);
    store.reserve_first_id(first.turn.session_id).unwrap();
    let mut refuse = |edit: fn(&mut FirstTurnRequest<GoalRequest>)| {
        let mut invalid = first.clone();
        edit(&mut invalid);
        assert!(matches!(
            apply_first(&mut store, &blobs, &invalid, 1),
            Err(StoreError::Invalid(_))
        ));
        assert_eq!(replay_first(&store, &invalid).unwrap(), None);
        assert_eq!(store.last_event_sequence().unwrap(), 0);
        assert!(matches!(
            store.get_session(first.turn.session_id),
            Err(StoreError::NotFound { .. })
        ));
        assert!(matches!(
            store.execute(&CommandRequest::new(first.create.clone()), 2),
            Err(StoreError::Conflict(_))
        ));
        assert_eq!(backups(&dir), 0);
    };
    refuse(|f| f.turn.session_id = SessionId::new());
    refuse(|f| f.draft = f.turn.session_id);
    refuse(|f| {
        if let Command::CreateSession { parent_id, .. } = &mut f.create {
            *parent_id = Some(f.draft);
        }
    });
    refuse(|f| {
        if let GoalUserCommand::Create { spec } = &mut f.turn.command {
            spec.objective = "a".repeat(65 * 1024);
        }
    });
    refuse(|f| {
        if let GoalUserCommand::Create { spec } = &mut f.turn.command {
            spec.criteria = vec![String::new()];
        }
    });
    refuse(|f| {
        f.turn.command = GoalUserCommand::Pause {
            target: GoalTarget {
                id: GoalId::new(),
                revision: 1,
            },
        }
    });
    assert_eq!(
        apply_first(&mut store, &blobs, &first, 3)
            .unwrap()
            .disposition,
        CommandDisposition::Applied
    );
}

#[test]
fn first_goal_commit_fault_leaves_no_chat_or_the_exact_receipt_after_restart() {
    for side in ["before", "after"] {
        let (dir, blobs, mut store) = journal();
        let db = dir.path().join("journal");
        let first = request(true, true, true);
        let guard = FaultPlan::new()
            .at(
                &format!("journal.commit.{side}/goal.operation"),
                Action::Error(Errno::Eio),
            )
            .scoped(&db)
            .install();
        assert!(matches!(
            apply_first(&mut store, &blobs, &first, 1),
            Err(StoreError::Io(_))
        ));
        assert_eq!(guard.hits(&format!("journal.commit.{side}")), 1);
        drop(guard);
        drop(store);

        let mut store = Store::open(&db).unwrap();
        let receipt = replay_first(&store, &first).unwrap();
        let id = first.turn.session_id;
        if side == "before" {
            assert_eq!(store.last_event_sequence().unwrap(), 0);
            assert!(matches!(
                store.get_session(id),
                Err(StoreError::NotFound { .. })
            ));
            assert_eq!(receipt, None);
        } else {
            assert_eq!(
                receipt.unwrap().last_event,
                store.last_event_sequence().unwrap()
            );
            assert!(store.chat_tool_flags(id).unwrap().flags.no_mcp);
            assert_eq!(
                store.chat_model_preferences(id).unwrap().model,
                first.preferences.model
            );
        }
        let retry = apply_first(&mut store, &blobs, &first, 2).unwrap();
        if let Some(saved) = receipt {
            assert_eq!(retry.disposition, CommandDisposition::Replayed);
            assert_eq!(retry.outcome, saved);
        } else {
            assert_eq!(retry.disposition, CommandDisposition::Applied);
        }
        assert_eq!(
            store.active_goal(id).unwrap().unwrap().id,
            GoalId(first.turn.id.0)
        );
        assert_eq!(store.list_goals(id, None, 5).unwrap().len(), 1);
        assert_eq!(store.active_run(id).unwrap(), None);
    }
}
