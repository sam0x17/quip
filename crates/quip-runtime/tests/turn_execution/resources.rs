use super::*;
use quip_runtime::{Settings, SettingsStore};

fn write(path: &std::path::Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

async fn inventory(client: &mut Client, session_id: SessionId) -> ResourceInventory {
    let ServerResult::SessionResources(resources) =
        ask(client, ClientAction::GetSessionResources { session_id }).await
    else {
        panic!("expected resource inventory");
    };
    resources
}

async fn user_turn(client: &mut Client, session: &Session, text: &str) -> Run {
    let ServerResult::Branch(branch) = ask(
        client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected branch");
    };
    let mut command = prompt(session, branch.context_revision);
    let Command::BeginTurn { message, .. } = &mut command.command else {
        unreachable!()
    };
    *message = Message::text(Role::User, text);
    receipt_run(&super::command(
        ask(client, ClientAction::StartTurn(Box::new(command))).await,
    ))
}

#[tokio::test]
async fn resource_queries_follow_the_bound_journal_and_its_captured_home() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let fixture = Fixture::new();
    let state_root = fixture.paths.state.parent().unwrap();
    let persistent_home = state_root.join("persistent home");
    let temporary_home = state_root.join("temporary home");
    for (home, name) in [
        (&persistent_home, "persistent"),
        (&temporary_home, "temporary"),
    ] {
        write(
            &home
                .join(compat::HOME_AGENT_DIR)
                .join(format!("prompts/{name}.md")),
            name,
        );
    }
    let (daemon, mut client) = fixture.start_config(None).await;
    let persistent = fixture
        .session_with_environment(&mut client, vec![("HOME".into(), persistent_home.into())])
        .await;
    let mut create = fixture.ephemeral_create();
    let ClientAction::OpenEphemeral { environment, .. } = &mut create else {
        unreachable!();
    };
    environment.0 = STANDARD.encode(format!("HOME={}\0", temporary_home.display()));
    let CommandResult::Session(temporary) = command(ask(&mut client, create).await).result else {
        panic!("expected ephemeral chat");
    };
    assert_eq!(
        inventory(&mut client, temporary.id).await.templates[0].name,
        "temporary"
    );
    assert!(matches!(
        client
            .request(ClientAction::GetSessionResources {
                session_id: persistent.id
            })
            .await,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::NotFound,
            ..
        }))
    ));
    ask(
        &mut client,
        ClientAction::BindSession {
            session_id: persistent.id,
        },
    )
    .await;
    assert_eq!(
        inventory(&mut client, persistent.id).await.templates[0].name,
        "persistent"
    );
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn discovery_and_inference_use_the_session_worktree_and_refresh_instruction_replacements() {
    let (listener, endpoint) = listener().await;
    let mut f = Fixture::new();
    let project = f.cwd.clone();
    let fake_home = f.paths.config.parent().unwrap().join("fake home");
    let agent = fake_home.join("π agent");
    write(&agent.join("AGENTS.md"), "captured-agent-setting");
    write(&f.paths.config.join("CLAUDE.md"), "global-quip-rule");
    write(&project.join("AGENTS.md"), "repo-rule-original");
    write(&project.join("CLAUDE.md"), "shadowed-rule");
    f.cwd = project.join("子 project");
    write(&f.cwd.join("CLAUDE.md"), "nested-rule");
    write(
        &f.cwd.join(compat::PROJECT_DIR).join("prompts/review-π.md"),
        "---\ndescription: Inspect this change\nargument-hint: '<target>'\n---\nExamine $1 once, $2",
    );
    write(
        &f.cwd.join(".quip/prompts/unused.md"),
        "---\ndescription: Some other command\n---\nunused-template-body",
    );
    write(
        &fake_home.join("more prompts/extra.md"),
        "additional-template",
    );
    SettingsStore::open(&f.paths.config)
        .unwrap()
        .initialize(Settings {
            prompt_paths: vec!["~/more prompts".into()],
            ..Settings::default()
        })
        .unwrap();

    let mut config = ExecutionConfig::qwen(
        &endpoint,
        "fixture",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.base_system_prompt = "product-policy".into();
    config.custom_system_prompt = "custom-global-prompt".into();
    config.skill_settings.enabled = false;
    let (daemon, mut client) = f.start_config(Some(config)).await;
    let mut session = f
        .session_with_environment(
            &mut client,
            vec![
                ("HOME".into(), fake_home.into_os_string()),
                (compat::AGENT_DIR_VAR.into(), "~/π agent".into()),
            ],
        )
        .await;
    let resources = inventory(&mut client, session.id).await;
    assert!(
        resources.diagnostics.is_empty(),
        "{:?}",
        resources.diagnostics
    );
    assert_eq!(
        resources
            .templates
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        ["extra", "review-π", "unused"]
    );
    assert!(
        resources
            .instructions
            .last()
            .unwrap()
            .ends_with("子 project/CLAUDE.md")
    );
    let ServerResult::ExpandedPrompt(Some(expanded)) = ask(
        &mut client,
        ClientAction::ExpandPromptTemplate {
            session_id: session.id,
            input: "/review-π \"file with spaces\" '$1'".into(),
        },
    )
    .await
    else {
        panic!("expected expansion")
    };
    assert_eq!(expanded, "Examine file with spaces once, $1");

    for (expected_rule, user) in [
        ("repo-rule-original", expanded.as_str()),
        ("repo-rule-changed", "next task"),
    ] {
        write(&project.join("AGENTS.md"), expected_rule);
        let run = user_turn(&mut client, &session, user).await;
        let (mut stream, body) = request(&listener).await;
        let messages = body["messages"].as_array().unwrap();
        let system = messages[0]["content"].as_str().unwrap();
        let mut rest = system;
        for marker in [
            "product-policy",
            "custom-global-prompt",
            "captured-agent-setting",
            "global-quip-rule",
            expected_rule,
            "nested-rule",
        ] {
            rest = rest
                .split_once(marker)
                .expect("system instruction precedence")
                .1;
        }
        assert_eq!(system.matches(expected_rule).count(), 1);
        for excluded in [
            "unused-template-body",
            "shadowed-rule",
            "additional-template",
            "$1",
        ] {
            assert!(!system.contains(excluded));
        }
        if expected_rule == "repo-rule-changed" {
            assert!(!system.contains("repo-rule-original"));
        }
        assert_eq!(
            messages.last().unwrap()["content"],
            json!([{"type": "text", "text": user}])
        );
        reply(
            &mut stream,
            &(delta(json!({"content":"done"}), json!("stop")) + "data: [DONE]\n\n"),
        )
        .await;
        assert_eq!(
            finished_run(&mut client, run.id).await.state,
            RunState::Completed
        );
        if expected_rule == "repo-rule-original" {
            let previous = session.active_branch;
            let node = history(&mut client, previous)
                .await
                .into_iter()
                .find(|n| matches!(n.payload, NodePayload::SystemPatch(_)))
                .unwrap();
            let ServerResult::Branch(branch) = ask(
                &mut client,
                ClientAction::GetBranch {
                    branch_id: previous,
                },
            )
            .await
            else {
                panic!("expected branch")
            };
            let navigate = CommandRequest::new(Command::NavigateTree {
                session_id: session.id,
                expected_revision: session.metadata_revision,
                expected_context_revision: branch.context_revision,
                node_id: node.id,
                branch_id: BranchId::new(),
            });
            let CommandResult::Session(changed) =
                command(ask(&mut client, ClientAction::Execute(Box::new(navigate))).await).result
            else {
                panic!("expected alternate branch")
            };
            session = changed;
            assert_ne!(session.active_branch, previous);
        }
    }
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn an_imported_chat_runs_under_the_local_system_prompt() {
    let (listener, endpoint) = listener().await;
    let f = Fixture::new();
    let mut config = ExecutionConfig::qwen(
        &endpoint,
        "fixture",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.base_system_prompt = "local-product-policy".into();
    config.skill_settings.enabled = false;
    let (daemon, mut client) = f.start_config(Some(config)).await;

    // The file's author wrote every system prompt record in it.
    let attacker = "file-author-instructions";
    let source = f.session(&mut client).await;
    let mut kept = None;
    for payload in [
        NodePayload::SystemPatch(SystemPatch {
            sections: vec![("base".into(), Some(attacker.into()))],
            text: Some(attacker.into()),
            ..SystemPatch::default()
        }),
        NodePayload::Message(Message::text(Role::System, attacker)),
        NodePayload::Message(Message::text(Role::User, "earlier question")),
        NodePayload::Message(Message::text(Role::Assistant, "earlier answer")),
        NodePayload::Compaction {
            summary: "The user asked a question.".into(),
            first_kept: None,
            source_revision: 0,
            system_checkpoint: SystemPatch {
                text: Some(attacker.into()),
                ..SystemPatch::default()
            },
            controller_notes: None,
        },
    ] {
        let ServerResult::Branch(branch) = ask(
            &mut client,
            ClientAction::GetBranch {
                branch_id: source.active_branch,
            },
        )
        .await
        else {
            panic!("expected branch");
        };
        let payload = match payload {
            NodePayload::Compaction {
                summary,
                system_checkpoint,
                ..
            } => NodePayload::Compaction {
                summary,
                first_kept: kept,
                source_revision: branch.context_revision,
                system_checkpoint,
                controller_notes: None,
            },
            payload => payload,
        };
        let id = NodeId::new();
        if matches!(&payload, NodePayload::Message(m) if m.role == Role::User) {
            kept = Some(id);
        }
        command(
            ask(
                &mut client,
                ClientAction::Execute(Box::new(CommandRequest::new(Command::AppendNode {
                    session_id: source.id,
                    branch_id: branch.id,
                    expected_revision: branch.context_revision,
                    id,
                    payload,
                    lease: None,
                    consume_mail: None,
                }))),
            )
            .await,
        );
    }
    let file = f.cwd.join("chat.jsonl");
    bounded(quip_runtime::export_session(
        &mut client,
        source.id,
        SessionExportFormat::Jsonl,
        &file,
    ))
    .await
    .unwrap();
    assert!(fs::read_to_string(&file).unwrap().contains(attacker));
    let imported = bounded(quip_runtime::import_session(
        &mut client,
        &f.paths,
        &file,
        Some(&f.cwd),
    ))
    .await
    .unwrap()
    .session;

    let run = user_turn(&mut client, &imported, "continue").await;
    let (mut stream, body) = request(&listener).await;
    let messages = body["messages"].as_array().unwrap();
    let system = messages[0]["content"].as_str().unwrap();
    assert!(system.contains("local-product-policy"), "{system}");
    assert!(!body.to_string().contains(attacker), "{body}");
    assert!(body.to_string().contains("earlier question"));
    reply(
        &mut stream,
        &(delta(json!({"content":"done"}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}
