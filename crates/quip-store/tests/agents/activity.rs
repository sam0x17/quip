use super::*;

#[test]
fn picker_and_status_show_a_standalone_timer_until_cancelled() {
    let mut f = Fixture::new();
    let root = f.root;
    let view = quip_store::MailView::running(PausedRootMail::Hold);
    let card = f.store.picker_card(root, view, 1).unwrap().0;
    let original = serde_json::to_value(&card).unwrap();
    assert!(original.get("background").is_none());
    assert_eq!(
        serde_json::from_value::<SessionCard>(original).unwrap(),
        card
    );
    assert_eq!(version(&f), 1);

    let lease = f.run(root, f.branch);
    let timer = timers::arm(&mut f, lease, 10);
    assert!(f.store.session_card(root).unwrap().background.is_empty());
    run_state(&mut f, lease, RunState::Completed);
    f.reopen();
    let card = f.store.picker_card(root, view, 11).unwrap().0;
    assert!(card.active_run.is_none());
    assert!(card.background.standalone_timer);
    assert!(!card.background.running_job);
    let rows = f.store.list_activity().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, root);
    assert_eq!(rows[0].state, "Waiting on timer");
    assert_eq!(rows[0].started_at, Some(10));
    assert_eq!(rows[0].run_id, None);

    assert!(f.store.cancel_timer(root, timer).unwrap());
    assert!(
        f.store
            .picker_card(root, view, 12)
            .unwrap()
            .0
            .background
            .is_empty()
    );
    assert!(f.store.list_activity().unwrap().is_empty());
}

// One long-lived picker connection, with another writer adding tables and work.
#[test]
fn picker_probes_refresh_after_another_writer_starts_work() {
    let mut f = Fixture::new();
    let reader = Store::open(&f.path).unwrap();
    let view = quip_store::MailView::running(PausedRootMail::Hold);
    let read = |id| {
        let (card, goal) = reader.picker_card(id, view, 100).unwrap();
        let mut expected = reader.session_card(id).unwrap();
        expected.mail = reader.mail_badges(id, view, 100).unwrap();
        assert_eq!(card, expected);
        assert_eq!(goal, reader.active_goal(id).unwrap());
        card
    };
    let (root, branch) = (f.root, f.branch);
    assert_eq!(read(root).shell, None);
    assert_eq!(version(&f), 1);

    let child = f.spawn(root);
    assert!(read(child.id).agent.is_some());
    assert!(read(root).agent.is_none());
    assert_eq!(version(&f), 16);
    let lease = f.run(root, branch);
    let timer = timers::arm(&mut f, lease, 10);
    assert!(!read(root).background.standalone_timer);
    run_state(&mut f, lease, RunState::Completed);
    assert!(read(root).background.standalone_timer);
    assert!(f.store.cancel_timer(root, timer).unwrap());
    assert!(read(root).background.is_empty());

    let state = f
        .blobs
        .put(b"1".as_slice(), GOAL_STATE_MEDIA_TYPE, 1)
        .unwrap();
    f.store
        .execute_goal_operation(&f.blobs, CommandId::new(), &"create", 13, |tx| {
            tx.create_goal(
                GoalId::new(),
                root,
                GoalSlot::Active,
                GoalCheckpoint {
                    controller_revision: 1,
                    status: GoalStatusKind::Blocked,
                    wake_at: None,
                    attempt: None,
                    state,
                },
            )?;
            Ok(())
        })
        .unwrap();
    assert!(reader.active_goal(root).unwrap().is_some());
    assert_eq!(read(root).shell, None);
    f.store
        .start_user_shell(
            &UserShellRequest {
                id: CommandId::new(),
                session_id: root,
                branch_id: branch,
                command: "echo private-shell".into(),
                exclude_from_context: false,
            },
            14,
        )
        .unwrap();
    let card = read(root);
    assert_eq!(card.shell, Some(SessionShellActivity::Running));
    assert!(
        !serde_json::to_string(&card)
            .unwrap()
            .contains("private-shell")
    );
    assert_eq!(read(child.id).shell, None);
}

#[test]
fn activity_projects_live_tools_without_their_input_and_never_upgrades_the_journal() {
    let mut fixture = Fixture::new();
    assert!(fixture.store.list_activity().unwrap().is_empty());
    let lease = fixture.run(fixture.root, fixture.branch);
    let tool = tool_call(
        &mut fixture,
        lease,
        "bash",
        serde_json::json!({"command": "echo private-argument"}),
        EffectKind::Unknown,
    );
    let rows = fixture.store.list_activity().unwrap();
    assert_eq!(version(&fixture), 1);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, fixture.root);
    assert_eq!(rows[0].name, "Parent chat");
    assert_eq!(rows[0].state, "Running bash");
    assert_eq!(rows[0].run_id, Some(lease.run_id));
    assert_eq!(rows[0].started_at, Some(2));
    assert!(
        !serde_json::to_string(&rows)
            .unwrap()
            .contains("private-argument")
    );
    settle_wait(&mut fixture, lease, tool);
    assert!(fixture.store.list_activity().unwrap().is_empty());
    assert_eq!(version(&fixture), 1);
}

#[test]
fn activity_groups_work_under_its_root_and_excludes_closed_children_after_reopen() {
    for (run, state) in [
        (RunState::Completed, AgentState::Complete),
        (RunState::Interrupted, AgentState::Failed),
    ] {
        let mut fixture = Fixture::new();
        let child = fixture.spawn(fixture.root);
        let rows = fixture.store.list_activity().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, fixture.root);
        assert_eq!(rows[0].state, "Idle");
        assert_eq!(rows[1].id, child.id);
        assert_eq!(rows[1].root_id, fixture.root);
        assert_eq!(rows[1].parent_id, Some(fixture.root));
        assert_eq!(rows[1].state, "Queued");
        assert_eq!(rows[1].model, child.model);
        assert!(
            !serde_json::to_string(&rows)
                .unwrap()
                .contains(&child.objective)
        );

        let lease = fixture.run_agent(&child);
        let root = fixture.run(fixture.root, fixture.branch);
        let rows = fixture.store.list_activity().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].run_id, Some(root.run_id));
        assert_eq!(rows[1].run_id, Some(lease.run_id));
        assert_eq!(rows[1].state, "Thinking");
        run_state(&mut fixture, lease, run);
        let running = fixture.store.get_agent(child.id).unwrap();
        fixture
            .operation(AgentActor::Controller, &change(&running, state))
            .unwrap();
        fixture.reopen();
        let rows = fixture.store.list_activity().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, fixture.root);
    }
}

#[test]
fn activity_bounds_shell_rows_and_omits_their_commands() {
    let mut store = Store::in_memory().unwrap();
    for _ in 0..=MAX_ACTIVITY_ROWS {
        let session_id = SessionId::new();
        let branch_id = BranchId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: session_id,
                    branch_id,
                    parent_id: None,
                    cwd: "/project".into(),
                    name: "x".repeat(160),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap();
        store
            .start_user_shell(
                &UserShellRequest {
                    id: CommandId::new(),
                    session_id,
                    branch_id,
                    command: "echo private-shell".into(),
                    exclude_from_context: false,
                },
                2,
            )
            .unwrap();
    }
    let rows = store.list_activity().unwrap();
    assert_eq!(rows.len(), MAX_ACTIVITY_ROWS);
    assert!(
        rows.iter()
            .all(|row| row.state == "Running shell" && row.name.len() == 128)
    );
    assert!(
        !serde_json::to_string(&rows)
            .unwrap()
            .contains("private-shell")
    );
}

#[test]
fn activity_uses_the_selected_model_and_level() {
    let mut fixture = Fixture::new();
    let child = fixture.spawn(fixture.root);
    let mut prefs = fixture.store.chat_model_preferences(child.id).unwrap();
    prefs.model = Some("updated-model".into());
    prefs.thinking = Some(ReasoningLevel::Low);
    fixture
        .store
        .set_chat_model_preferences(child.id, prefs, 3)
        .unwrap();
    let rows = fixture.store.list_activity().unwrap();
    assert_eq!(rows[1].model, "updated-model");
    assert_eq!(rows[1].effort.as_deref(), Some("low"));
}
