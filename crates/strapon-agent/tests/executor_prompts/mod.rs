use super::*;
use strapon_agent::context::SystemState;

fn section<'a>(system: &'a SystemState, name: &str) -> Option<&'a str> {
    system
        .sections
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, text)| text.as_str())
}

fn custom_updates(history: &[ConversationNode]) -> Vec<Option<&str>> {
    history
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::SystemPatch(patch) => Some(&patch.sections),
            _ => None,
        })
        .flatten()
        .filter(|(name, _)| name == "custom_prompt")
        .map(|(_, text)| text.as_deref())
        .collect()
}

async fn execute(fixture: &Fixture) -> TurnOutcome {
    tokio::time::timeout(
        Duration::from_secs(5),
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new()),
    )
    .await
    .unwrap()
    .unwrap()
}

fn resume(fixture: &mut Fixture) {
    let mut store = fixture.journal.store.lock().unwrap();
    let current = store.get_run(fixture.run.id).unwrap();
    let result = store
        .execute(
            &CommandRequest::new(Command::ResumeRun {
                run_id: current.id,
                expected_epoch: current.epoch,
            }),
            1_002,
        )
        .unwrap();
    let CommandResult::Run(run) = result.result else {
        panic!("resume must return a fresh lease");
    };
    fixture.run = run;
}

#[tokio::test]
async fn reused_chat_reconciles_changed_removed_and_unchanged_custom_prompts() {
    let settings = [
        "Keep edits small.",
        "Keep edits small.",
        "Explain changed behavior.",
        "",
        "",
        "  \n",
    ];
    let mut replies = vec![tool_reply(
        "write-first",
        "write",
        json!({"path":"boundary.txt","content":"saved"}),
    )];
    replies.extend(settings.iter().map(|_| answer("Ready.")));
    let server = FakeServer::start(replies).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    skill_execution::install_skill(&mut fixture, "Keep useful technical detail.");
    fixture.append(NodePayload::SystemPatch(SystemPatch {
        sections: vec![(
            "project".into(),
            Some("Preserve project instructions.".into()),
        )],
        ..SystemPatch::default()
    }));
    let original = project_native(&fixture.history()).unwrap();
    fixture.executor.base_system_prompt = "A new default must not replace this chat's base.".into();
    let mut expected_updates = Vec::new();
    let mut prior_setting = "";
    for (index, desired) in settings.iter().copied().enumerate() {
        if index != 0 {
            skill_execution::begin_followup(&mut fixture, "Continue this chat.");
        }
        let before = fixture.history();
        fixture.executor.custom_system_prompt = desired.into();
        *fixture
            .journal
            .expected_custom_prompt_before_tool
            .lock()
            .unwrap() = Some(desired.into());
        assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
        if desired != prior_setting {
            expected_updates.push((!desired.is_empty()).then_some(desired));
        }
        prior_setting = desired;
        let history = fixture.history();
        assert!(
            history.starts_with(&before),
            "raw history must stay unchanged"
        );
        assert_eq!(custom_updates(&history), expected_updates);
        let projection = project_native(&history).unwrap();
        assert_eq!(projection.system.content, original.system.content);
        assert_eq!(
            section(&projection.system, "custom_prompt"),
            (!desired.is_empty()).then_some(desired)
        );
        assert_eq!(
            section(&projection.system, "project"),
            Some("Preserve project instructions.")
        );
        assert!(
            section(&projection.system, "skills")
                .unwrap()
                .contains("fix-slop")
        );
        assert_eq!(
            projection.system.tools.len(),
            original.system.tools.len() + 1
        );
        assert!(
            projection
                .system
                .tools
                .iter()
                .any(|tool| tool.name == "load_skill")
        );
    }
    let requests = server.finish().await;
    assert_eq!(requests.len(), settings.len() + 1);
    for (request, desired) in requests
        .iter()
        .zip(std::iter::once(settings[0]).chain(settings))
    {
        let system = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "system")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(system.starts_with(&original.system.content));
        assert!(!system.contains("A new default"));
        assert!(system.contains("fix-slop"));
        for prompt in ["Keep edits small.", "Explain changed behavior."] {
            assert_eq!(
                system.matches(prompt).count(),
                usize::from(desired == prompt)
            );
        }
        if desired == "  \n" {
            assert!(system.ends_with("\n\n  \n"));
        }
    }
}

#[tokio::test]
async fn restarted_compacted_chat_reconciles_prompt_before_pending_tool_dispatch() {
    let server = FakeServer::start(vec![
        capacity_error(),
        answer("The user requested a file write, a read, and a report. No tools have run yet."),
        capacity_error(),
        answer("The recovered tool completed."),
    ])
    .await;
    let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
    skill_execution::install_skill(&mut fixture, "Keep useful technical detail.");
    fixture.executor.custom_system_prompt = "Before restart.".into();
    fixture.append(NodePayload::SystemPatch(SystemPatch {
        sections: vec![("project".into(), Some("Keep project policy.".into()))],
        ..SystemPatch::default()
    }));
    assert!(matches!(
        execute(&fixture).await,
        TurnOutcome::Blocked { .. }
    ));
    let compacted = fixture.history();
    let checkpoint = compacted
        .iter()
        .find_map(|node| match &node.payload {
            NodePayload::Compaction {
                system_checkpoint, ..
            } => Some(system_checkpoint.clone()),
            _ => None,
        })
        .expect("capacity recovery must have persisted a checkpoint");
    assert!(
        checkpoint
            .sections
            .contains(&("custom_prompt".into(), Some("Before restart.".into())))
    );
    let baseline = project_native(&compacted).unwrap();
    resume(&mut fixture);
    fixture.append(NodePayload::Message(call_message(
        "pending-after-restart",
        "write",
        json!({"path":"after-restart.txt","content":"recovered once"}),
    )));
    let before_restart = fixture.history();
    {
        let mut store = fixture.journal.store.lock().unwrap();
        drop(std::mem::replace(&mut *store, Store::in_memory().unwrap()));
        *store = Store::open(fixture.root.path().join("sessions.sqlite3")).unwrap();
        let recovered = store.recover_interrupted(1_003).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].state, RunState::Interrupted);
    }
    assert_eq!(fixture.history(), before_restart);
    resume(&mut fixture);
    let mut restarted_executor = fixture.executor.clone();
    restarted_executor.custom_system_prompt = "After restart.".into();
    fixture.executor = restarted_executor;
    *fixture
        .journal
        .expected_custom_prompt_before_tool
        .lock()
        .unwrap() = Some("After restart.".into());
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    assert_eq!(
        std::fs::read_to_string(fixture.root.path().join("after-restart.txt")).unwrap(),
        "recovered once"
    );
    assert_eq!(fixture.tools().len(), 1);
    let history = fixture.history();
    assert!(history.starts_with(&before_restart));
    assert_eq!(
        custom_updates(&history),
        vec![Some("Before restart."), Some("After restart.")]
    );
    let projection = project_native(&history).unwrap();
    assert_eq!(projection.system.content, baseline.system.content);
    assert_eq!(projection.system.tools, baseline.system.tools);
    assert_eq!(
        section(&projection.system, "skills"),
        section(&baseline.system, "skills")
    );
    assert_eq!(
        section(&projection.system, "project"),
        Some("Keep project policy.")
    );
    assert_eq!(
        section(&projection.system, "custom_prompt"),
        Some("After restart.")
    );
    assert_eq!(projection.checkpoint_summary, baseline.checkpoint_summary);
    let requests = server.finish().await;
    let last_system = requests.last().unwrap()["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "system")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(last_system.contains("After restart."));
    assert!(!last_system.contains("Before restart."));
}
