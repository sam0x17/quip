use super::*;
use quip_tools::skills::{DiscoveryLimits, SkillPaths, SkillSettings, discover};

pub(super) fn install_skill(fixture: &mut Fixture, body: &str) -> (std::path::PathBuf, String) {
    let path = fixture.root.path().join(".codex/skills/fix-slop/SKILL.md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let source = format!(
        "---\nname: fix-slop\ndescription: Improve technical prose for the user.\n---\n{body}"
    );
    std::fs::write(&path, &source).unwrap();
    fixture.executor.skill_catalog = Some(Arc::new(
        discover(
            &SkillPaths::from_home(fixture.root.path()),
            &SkillSettings::default(),
            &DiscoveryLimits::default(),
        )
        .unwrap(),
    ));
    (path, source)
}

pub(super) fn begin_followup(fixture: &mut Fixture, text: &str) {
    let mut store = fixture.journal.store.lock().unwrap();
    let revision = store
        .get_branch(fixture.run.branch_id)
        .unwrap()
        .context_revision;
    let result = store
        .execute(
            &CommandRequest::new(Command::BeginTurn {
                id: RunId::new(),
                session_id: fixture.run.session_id,
                branch_id: fixture.run.branch_id,
                expected_revision: revision,
                user_node_id: NodeId::new(),
                message: Message::text(Role::User, text),
                from_queue: None,
                supersede: None,
            }),
            1_001,
        )
        .unwrap();
    let CommandResult::Run(run) = result.result else {
        panic!("followup run");
    };
    fixture.run = run;
}

#[tokio::test]
async fn model_selects_skill_then_receives_complete_body_once_with_durable_provenance() {
    let server = FakeServer::start(vec![
        tool_reply("skill-1", "load_skill", json!({"name":"fix-slop"})),
        tool_reply("skill-2", "load_skill", json!({"name":"fix-slop"})),
        answer("Edited the prose using the loaded instructions."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let body = format!(
        "BODY_BEGIN_ONLY_AFTER_LOAD\n{}\nBODY_END_MUST_NOT_TRUNCATE",
        "Preserve the author's meaning and useful examples.\n".repeat(1000)
    );
    let (path, source) = install_skill(&mut fixture, &body);
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    let first = serde_json::to_string(&requests[0]).unwrap();
    assert!(first.contains("fix-slop"));
    assert!(first.contains("Improve technical prose"));
    assert!(!first.contains("BODY_BEGIN_ONLY_AFTER_LOAD"));
    assert!(
        requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "load_skill")
    );
    let first_loaded = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        first_loaded.contains(&source),
        "complete source, including its tail, must reach the next model request"
    );
    let last_tools: Vec<_> = requests[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(last_tools.len(), 2);
    assert_eq!(
        last_tools
            .iter()
            .filter(|message| message["content"]
                .as_str()
                .unwrap()
                .contains("BODY_END_MUST_NOT_TRUNCATE"))
            .count(),
        1
    );
    assert!(
        last_tools[1]["content"]
            .as_str()
            .unwrap()
            .contains("already loaded")
    );
    let tools = fixture.tools();
    assert_eq!(tools.len(), 2);
    assert!(
        tools
            .iter()
            .all(|tool| tool.effect == EffectKind::ReadOnly && tool.state == ToolState::Settled)
    );
    let first_outcome = tools[0].outcome.as_ref().unwrap();
    let [
        ContentBlock::Skill {
            name,
            source_path,
            source: blob,
        },
    ] = first_outcome.content.as_slice()
    else {
        panic!("exact skill marker");
    };
    assert_eq!(name, "fix-slop");
    assert_eq!(
        source_path,
        std::fs::canonicalize(&path).unwrap().to_str().unwrap()
    );
    assert_eq!(
        first_outcome.structured_content["skill"]["sha256"],
        blob.sha256
    );
    assert_eq!(
        tools[1].outcome.as_ref().unwrap().structured_content["already_loaded"],
        true
    );
    let mut stored = String::new();
    std::io::Read::read_to_string(
        &mut fixture.executor.blobs.open_reader(blob).unwrap(),
        &mut stored,
    )
    .unwrap();
    assert_eq!(stored, source);
    let history = fixture.history();
    assert!(
        !serde_json::to_string(&history)
            .unwrap()
            .contains("BODY_BEGIN_ONLY_AFTER_LOAD"),
        "journal stores the immutable blob reference, not a large inline source"
    );
    std::fs::write(path, "edited externally after the turn").unwrap();
    let projection = project_native(&history).unwrap();
    let replay = quip_agent::bridge::prepare_request(
        &projection,
        &fixture.executor.blobs,
        &fixture.executor.request_options,
    )
    .unwrap();
    assert!(replay.messages.iter().any(|message| matches!(message, quip_models::RequestMessage::Tool {content,..} if content.contains(&source))), "replay must use saved immutable bytes, not the changed skill file");
}

#[tokio::test]
async fn changed_source_becomes_a_settled_read_only_error_without_loading_its_body() {
    let server = FakeServer::start(vec![
        tool_reply("skill", "load_skill", json!({"name":"fix-slop"})),
        answer("The source changed and needs rediscovery."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let (path, _) = install_skill(&mut fixture, "ORIGINAL_BODY");
    std::fs::write(
        path,
        "---\nname: fix-slop\ndescription: changed\n---\nCHANGED_BODY",
    )
    .unwrap();
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    let tools = fixture.tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].state, ToolState::Settled);
    assert_eq!(tools[0].effect, EffectKind::ReadOnly);
    assert!(tools[0].outcome.as_ref().unwrap().is_error);
    let requests = server.finish().await;
    let wire = serde_json::to_string(&requests).unwrap();
    assert!(!wire.contains("ORIGINAL_BODY"));
    assert!(!wire.contains("CHANGED_BODY"));
    assert!(wire.contains("rediscover"));
}

#[tokio::test]
async fn next_turn_removes_disabled_skill_index_and_tool_schema() {
    let server = FakeServer::start(vec![answer("First turn."), answer("Second turn.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    install_skill(&mut fixture, "UNLOADED_BODY");
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    begin_followup(&mut fixture, "Continue with skills disabled.");
    fixture.executor.skill_catalog = None;
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    let requests = server.finish().await;
    assert!(
        requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "load_skill")
    );
    assert!(
        requests[1]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool["function"]["name"] != "load_skill")
    );
    assert!(
        requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "system")
            .all(|message| !message["content"]
                .as_str()
                .unwrap()
                .contains("Improve technical prose"))
    );
    let projection = project_native(&fixture.history()).unwrap();
    assert!(
        projection
            .system
            .sections
            .iter()
            .all(|(name, _)| name != "skills")
    );
}

#[tokio::test]
async fn turn_boundary_refreshes_loaded_bodies_and_records_edits_without_eager_unused_loads() {
    let server = FakeServer::start(vec![
        tool_reply("skill", "load_skill", json!({"name":"fix-slop"})),
        answer("First turn."),
        answer("Unchanged source."),
        answer("Updated source."),
        answer("Skills disabled."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let (path, old_source) = install_skill(&mut fixture, "ORIGINAL_LOADED_INSTRUCTIONS");
    let unused = fixture.root.path().join(".codex/skills/unused/SKILL.md");
    std::fs::create_dir_all(unused.parent().unwrap()).unwrap();
    std::fs::write(
        unused,
        b"---\nname: unused\ndescription: Unused skill with an unreadable body.\n---\n\xff",
    )
    .unwrap();
    fixture.executor.skill_catalog = Some(Arc::new(
        discover(
            &SkillPaths::from_home(fixture.root.path()),
            &SkillSettings::default(),
            &DiscoveryLimits::default(),
        )
        .unwrap(),
    ));
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    let old_tool = fixture.tools()[0].clone();
    let old_node = fixture.history().into_iter().find(|node| matches!(&node.payload,
        NodePayload::Message(message) if message.role == Role::Tool && message.content.iter().any(|block| matches!(block,ContentBlock::Skill{..}))
    )).unwrap();
    begin_followup(&mut fixture, "Keep using the current instructions.");
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    assert!(
        fixture
            .history()
            .iter()
            .all(|node| !matches!(node.payload, NodePayload::ContextEdit { .. })),
        "an unchanged loaded source needs no context edit"
    );
    let (_, new_source) = install_skill(&mut fixture, "REVISED_LOADED_INSTRUCTIONS");
    assert!(path.exists());
    begin_followup(&mut fixture, "Use the revised instructions.");
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    let edits: Vec<_> = fixture
        .history()
        .into_iter()
        .filter(|node| matches!(node.payload, NodePayload::ContextEdit { .. }))
        .collect();
    assert_eq!(edits.len(), 1);
    assert!(
        matches!(&edits[0].payload, NodePayload::ContextEdit {target,replacement:Some(content)} if *target==old_node.id && content.iter().any(|block| matches!(block,ContentBlock::Skill{..})))
    );
    assert_eq!(
        fixture
            .journal
            .store
            .lock()
            .unwrap()
            .get_tool(old_tool.id)
            .unwrap(),
        old_tool,
        "the original settled tool outcome remains unchanged"
    );
    assert_eq!(
        fixture
            .history()
            .iter()
            .find(|node| node.id == old_node.id)
            .unwrap(),
        &old_node
    );
    begin_followup(&mut fixture, "Continue with skills disabled.");
    fixture.executor.skill_catalog = None;
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    let projection = project_native(&fixture.history()).unwrap();
    assert!(
        projection
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .all(|block| !matches!(block, ContentBlock::Skill { .. }))
    );
    let requests = server.finish().await;
    assert_eq!(requests.len(), 5);
    let turn_tools = |index: usize| {
        requests[index]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "tool")
            .map(|message| message["content"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(turn_tools(2).contains(&old_source));
    assert!(turn_tools(3).contains(&new_source));
    assert!(!turn_tools(3).contains("ORIGINAL_LOADED_INSTRUCTIONS"));
    assert!(!turn_tools(4).contains("ORIGINAL_LOADED_INSTRUCTIONS"));
    assert!(!turn_tools(4).contains("REVISED_LOADED_INSTRUCTIONS"));
    assert!(turn_tools(4).contains("unavailable for this turn"));
    assert!(
        !serde_json::to_string(&requests)
            .unwrap()
            .contains("skill body is not UTF-8"),
        "unused bodies must remain unread even when other loaded skills refresh"
    );
}

/// A turn that may not read files keeps the skills already in context and
/// records no edit, even when a source changed; the next turn that may read
/// files refreshes them. Only a missing catalog marks them unavailable.
#[tokio::test]
async fn a_turn_without_file_access_keeps_loaded_skills_for_the_next_permitted_turn() {
    let server = FakeServer::start(vec![
        tool_reply("skill", "load_skill", json!({"name":"fix-slop"})),
        answer("Loaded."),
        answer("No file access."),
        answer("Files readable again."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let (_, old_source) = install_skill(&mut fixture, "ORIGINAL_LOADED_INSTRUCTIONS");
    async fn run(fixture: &Fixture) -> TurnOutcome {
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap()
    }
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let (_, new_source) = install_skill(&mut fixture, "REVISED_LOADED_INSTRUCTIONS");
    begin_followup(&mut fixture, "Continue without file access.");
    fixture.executor.permissions = Some(AgentPermissions {
        files: AgentFileAccess::None,
        shell: false,
        ..AgentPermissions::FULL
    });
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let edits = |fixture: &Fixture| {
        fixture
            .history()
            .into_iter()
            .filter(|node| matches!(node.payload, NodePayload::ContextEdit { .. }))
            .count()
    };
    assert_eq!(edits(&fixture), 0);
    begin_followup(&mut fixture, "Use the revised instructions.");
    fixture.executor.permissions = Some(AgentPermissions::RESEARCH);
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    assert_eq!(edits(&fixture), 1);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 4);
    let turn_tools = |index: usize| {
        requests[index]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "tool")
            .map(|message| message["content"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let offers_load_skill = |index: usize| {
        requests[index]["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|tool| tool["function"]["name"] == "load_skill")
    };
    assert!(turn_tools(2).contains(&old_source));
    assert!(!turn_tools(2).contains("unavailable for this turn"));
    assert!(!offers_load_skill(2));
    assert!(turn_tools(3).contains(&new_source));
    assert!(!turn_tools(3).contains("ORIGINAL_LOADED_INSTRUCTIONS"));
    assert!(offers_load_skill(3));
}

/// A turn without file access still drops a loaded skill that this turn's
/// catalog no longer lists, because its files were deleted or it was added
/// to `disabled_skills`, and keeps the one it still lists, without reading
/// its changed file.
#[tokio::test]
async fn a_turn_without_file_access_drops_a_loaded_skill_the_catalog_no_longer_lists() {
    let server = FakeServer::start(vec![
        tool_reply("kept", "load_skill", json!({"name":"fix-slop"})),
        tool_reply("deleted", "load_skill", json!({"name":"tidy"})),
        tool_reply("disabled", "load_skill", json!({"name":"terse"})),
        answer("Loaded."),
        answer("No file access."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let skills = fixture.root.path().join(".codex/skills");
    for name in ["tidy", "terse"] {
        std::fs::create_dir_all(skills.join(name)).unwrap();
        std::fs::write(
            skills.join(name).join("SKILL.md"),
            format!(
                "---\nname: {name}\ndescription: Shorten prose.\n---\n{}_LOADED_INSTRUCTIONS",
                name.to_uppercase()
            ),
        )
        .unwrap();
    }
    let (_, old_source) = install_skill(&mut fixture, "ORIGINAL_LOADED_INSTRUCTIONS");
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    install_skill(&mut fixture, "REVISED_LOADED_INSTRUCTIONS");
    std::fs::remove_dir_all(skills.join("tidy")).unwrap();
    let catalog = discover(
        &SkillPaths::from_home(fixture.root.path()),
        &SkillSettings {
            disabled_skills: vec!["terse".into()],
            ..SkillSettings::default()
        },
        &DiscoveryLimits::default(),
    )
    .unwrap();
    assert_eq!(catalog.model_index().count(), 1);
    fixture.executor.skill_catalog = Some(Arc::new(catalog));
    begin_followup(&mut fixture, "Continue without file access.");
    fixture.executor.permissions = Some(AgentPermissions {
        files: AgentFileAccess::None,
        shell: false,
        ..AgentPermissions::FULL
    });
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    let edits = fixture
        .history()
        .into_iter()
        .filter(|node| matches!(node.payload, NodePayload::ContextEdit { .. }))
        .count();
    assert_eq!(edits, 2, "one for each skill no longer listed");
    let requests = server.finish().await;
    assert_eq!(requests.len(), 5);
    let tools = requests[4]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(tools.contains(&old_source), "{tools}");
    assert!(!tools.contains("REVISED_LOADED_INSTRUCTIONS"));
    assert!(!tools.contains("TIDY_LOADED_INSTRUCTIONS"));
    assert!(!tools.contains("TERSE_LOADED_INSTRUCTIONS"));
    for name in ["tidy", "terse"] {
        assert!(
            tools.contains(&format!(
                "Previously loaded skill {name:?} is unavailable for this turn: skill is not present in this catalog."
            )),
            "{tools}"
        );
    }
    assert!(!tools.contains("\"fix-slop\" is unavailable"));
}

/// Settings that take file reads away while the turn reads its loaded
/// skills again discard what it read: the request keeps the body loaded
/// before, as a turn that started without file access does.
#[tokio::test]
async fn a_narrowing_while_loaded_skills_are_read_keeps_the_earlier_bodies() {
    let server = FakeServer::start(vec![
        tool_reply("skill", "load_skill", json!({"name":"fix-slop"})),
        answer("Loaded."),
        answer("Narrowed while reading."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let (_, old_source) = install_skill(&mut fixture, "ORIGINAL_LOADED_INSTRUCTIONS");
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    let (_, new_source) = install_skill(&mut fixture, "REVISED_LOADED_INSTRUCTIONS");
    let read = stored_at(&fixture, &new_source);
    // The settings narrow as the turn stores the body it read again.
    fixture.executor.permission_ceiling = Some(Arc::new(move || {
        quip_agent::executor::Ceiling::Ready(if read.exists() {
            AgentPermissions {
                files: AgentFileAccess::None,
                shell: false,
                ..AgentPermissions::FULL
            }
        } else {
            AgentPermissions::FULL
        })
    }));
    begin_followup(&mut fixture, "Continue.");
    assert_eq!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new())
            .await
            .unwrap(),
        TurnOutcome::Completed
    );
    assert!(
        fixture
            .history()
            .iter()
            .all(|node| !matches!(node.payload, NodePayload::ContextEdit { .. }))
    );
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    let tools = requests[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(tools.contains(&old_source), "{tools}");
    assert!(!tools.contains("REVISED_LOADED_INSTRUCTIONS"));
    assert!(
        !requests[2]["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|tool| tool["function"]["name"] == "load_skill")
    );
}

/// Where the turn stores `source` once it reads it as a loaded skill.
pub(super) fn stored_at(fixture: &Fixture, source: &str) -> std::path::PathBuf {
    let reference = BlobStore::in_memory()
        .put(source.as_bytes(), "text/markdown", u64::MAX)
        .unwrap();
    fixture.root.path().join("blobs").join(reference.sha256)
}
