use super::*;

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
