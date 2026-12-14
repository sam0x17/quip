use super::*;
use quip_runtime::{
    CredentialMode, ExecutionSettings, ExternalQwenSettings, Settings, SettingsStore,
    settings::ExtensionSettings,
};

/// The compatible agent directory's skills below the home directory, and
/// the legacy project directory's skills below a chat's folder, as paths
/// relative to those folders.
fn compat_agent_skills(name: &str) -> String {
    format!("{}/skills/{name}", compat::HOME_AGENT_DIR)
}

fn compat_project_skills(name: &str) -> String {
    format!("{}/skills/{name}", compat::PROJECT_DIR)
}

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

/// The inventory's skills before the built-in ones, which come last, in
/// the order Quip writes them, and which the built-in skill tests check.
pub(super) fn own_skills(skills: &[SkillInfo]) -> &[SkillInfo] {
    let builtin: Vec<&str> = quip_tools::skills::BUILTIN_SKILLS
        .iter()
        .map(|skill| skill.name)
        .collect();
    let listed: Vec<&str> = skills.iter().map(|skill| skill.name.as_str()).collect();
    match listed.strip_suffix(builtin.as_slice()) {
        Some(own) => &skills[..own.len()],
        None => skills,
    }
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
            templates_only: false,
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

/// A `SKILL.md` under `home` with `frontmatter`, and its path. On macOS
/// `/tmp` is a symlink, so the path is not the canonical one.
fn skill(home: &std::path::Path, directory: &str, frontmatter: &str) -> String {
    let path = home.join(directory).join("SKILL.md");
    write(&path, &format!("---\n{frontmatter}\n---\nbody"));
    path.to_string_lossy().into_owned()
}

/// A skill under captured HOME and the path that may leave the daemon.
fn user_skill(home: &std::path::Path, directory: &str, frontmatter: &str) -> String {
    skill(home, directory, frontmatter);
    format!("~/{directory}/SKILL.md")
}

/// A daemon with inference whose chats run discovery under `home`.
async fn inference_daemon(f: &Fixture) -> (Daemon, Client, TcpListener) {
    let (listener, endpoint) = listener().await;
    let config = ExecutionConfig::qwen(
        &endpoint,
        "fixture",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    let (daemon, client) = f.start_config(Some(config)).await;
    (daemon, client, listener)
}

fn settings_with_extensions(f: &Fixture, prompt_paths: Vec<PathBuf>) -> SettingsStore {
    let mut on = ExtensionSettings::new("/opt/quip/bin/notes-extension");
    on.enabled = true;
    let mut settings = Settings {
        prompt_paths,
        ..Settings::default()
    };
    settings.extensions.insert("notes", on);
    settings
        .extensions
        .insert("off", ExtensionSettings::new("/opt/quip/bin/off-extension"));
    let store = SettingsStore::open(&f.paths.config).unwrap();
    store.initialize(settings).unwrap();
    store
}

fn break_settings(f: &Fixture) {
    fs::write(f.paths.config.join("settings.toml"), "schema_version = [").unwrap();
}

#[tokio::test]
async fn the_inventory_lists_the_skills_and_extensions_the_chat_offers() {
    let f = Fixture::new();
    let home = f.paths.config.parent().unwrap().join("home");
    let edit = user_skill(
        &home,
        ".codex/skills/edit",
        "name: edit\ndescription: |\n  Edit prose.\n  Keep it short.",
    );
    let broken = user_skill(&home, ".claude/skills/broken", "name: broken");
    // A skill whose frontmatter is not valid YAML, and a link to a skill
    // directory that is gone, which the listing shows as the daemon sends
    // them.
    let colon = user_skill(
        &home,
        ".claude/skills/colon",
        "name: colon\ndescription: Use when: needed",
    );
    let gone = home.join(".codex/skills/gone");
    let deleted = home.join("deleted");
    std::os::unix::fs::symlink(&deleted, &gone).unwrap();
    let skipped = user_skill(
        &home,
        ".claude/skills/edit",
        "name: edit\ndescription: Another edit",
    );
    let manual = user_skill(
        &home,
        ".claude/skills/manual",
        "name: manual\ndescription: By hand only\ndisable-model-invocation: true",
    );
    let review = user_skill(
        &home,
        "plugin/skills/review",
        "name: review\ndescription: Review a change",
    );
    write(
        &home.join(".claude/settings.json"),
        &json!({"enabledPlugins": {"docs@example": true}}).to_string(),
    );
    write(
        &home.join(".claude/plugins/installed_plugins.json"),
        &json!({"version": 2, "plugins": {"docs@example": [
            {"scope": "user", "installPath": home.join("plugin")}
        ]}})
        .to_string(),
    );
    settings_with_extensions(&f, Vec::new());
    let (daemon, mut client, _listener) = inference_daemon(&f).await;
    let session = f
        .session_with_environment(&mut client, vec![("HOME".into(), home.into())])
        .await;
    let resources = inventory(&mut client, session.id).await;
    let user = |name: &str, description: &str, path: &str| SkillInfo {
        name: name.into(),
        description: description.into(),
        path: path.into(),
        scope: ResourceScope::User,
        package: None,
        model_invocable: true,
    };
    assert_eq!(
        own_skills(&resources.skills),
        [
            user("edit", "Edit prose.", &edit),
            SkillInfo {
                model_invocable: false,
                ..user("manual", "By hand only", &manual)
            },
            SkillInfo {
                package: Some("plugin:docs@example".into()),
                ..user("review", "Review a change", &review)
            },
        ]
    );
    assert_eq!(
        resources.skill_diagnostics,
        [
            ResourceDiagnostic {
                severity: DiagnosticSeverity::Warning,
                path: Some("~/.codex/skills/gone".into()),
                message:
                    "broken link: ~/deleted does not exist; remove the link or restore its target"
                        .into(),
                collision: None,
            },
            ResourceDiagnostic {
                severity: DiagnosticSeverity::Warning,
                path: Some(broken),
                message: "skill description is missing".into(),
                collision: None,
            },
            ResourceDiagnostic {
                severity: DiagnosticSeverity::Warning,
                path: Some(colon),
                message: "invalid YAML frontmatter at line 3: a value contains ': '; \
                          quote the value"
                    .into(),
                collision: None,
            },
            ResourceDiagnostic {
                severity: DiagnosticSeverity::Warning,
                path: Some(skipped.clone()),
                message: "name \"edit\" collision".into(),
                collision: Some(ResourceCollision {
                    name: "edit".into(),
                    winner_path: edit.clone(),
                    loser_path: skipped,
                }),
            },
        ]
    );
    // Only an enabled extension may launch.
    assert_eq!(
        resources.extensions,
        [ExtensionInfo {
            name: "notes".into(),
            path: "/opt/quip/bin/notes-extension".into(),
            scope: ResourceScope::User,
        }]
    );

    // A chat without a captured HOME has no global skill sources, as its
    // turns have none.
    let homeless = f.session(&mut client).await;
    let resources = inventory(&mut client, homeless.id).await;
    assert!(resources.skills.is_empty() && resources.skill_diagnostics.is_empty());
    assert_eq!(resources.extensions.len(), 1);
    drop(client);
    daemon.stop().await;
}

/// The inventory's skills must be exactly the ones the chat's next turn
/// offers, from every source turns search. A source that turns gain and the
/// inventory does not, such as Quip's built-in skills on `main`, fails here.
#[tokio::test]
async fn the_inventory_lists_exactly_the_skills_the_next_turn_offers_the_model() {
    let (listener, endpoint) = listener().await;
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, request) = request(&listener).await;
        reply(
            &mut stream,
            &(delta(json!({"content":"Fixture complete."}), json!("stop")) + "data: [DONE]\n\n"),
        )
        .await;
        vec![request]
    })));
    let f = Fixture::new();
    let home = f.paths.config.parent().unwrap().join("home");
    skill(
        &home,
        ".codex/skills/edit",
        "name: edit\ndescription: Edit prose",
    );
    skill(
        &home,
        ".claude/skills/edit",
        "name: edit\ndescription: Shadowed",
    );
    skill(
        &home,
        ".claude/skills/review",
        "name: review\ndescription: Review",
    );
    skill(
        &home,
        ".claude/skills/manual",
        "name: manual\ndescription: By hand\ndisable-model-invocation: true",
    );
    skill(
        &home,
        "plugin/skills/docs",
        "name: docs\ndescription: Write docs",
    );
    write(
        &home.join(".claude/settings.json"),
        &json!({"enabledPlugins": {"docs@example": true}}).to_string(),
    );
    write(
        &home.join(".claude/plugins/installed_plugins.json"),
        &json!({"version": 2, "plugins": {"docs@example": [
            {"scope": "user", "installPath": home.join("plugin")}
        ]}})
        .to_string(),
    );
    // The user roots, with Markdown files directly in Quip's config
    // directory's, and the chat's project roots, where a project skill
    // cannot shadow a user's.
    write(
        &f.paths.config.join("skills/notes.md"),
        "---\nname: notes\ndescription: Take notes\n---\nbody",
    );
    skill(
        &home,
        ".agents/skills/agents",
        "name: agents\ndescription: Agents",
    );
    skill(
        &f.cwd,
        ".agents/skills/local",
        "name: local\ndescription: Local",
    );
    skill(
        &f.cwd,
        &compat_project_skills("review"),
        "name: review\ndescription: Project",
    );
    fs::create_dir(f.cwd.join(".git")).unwrap();
    let (daemon, mut client) = f.start(&endpoint).await;
    let session = f
        .session_with_environment(
            &mut client,
            vec![
                ("HOME".into(), home.into()),
                ("SHELL".into(), "/bin/sh".into()),
            ],
        )
        .await;
    let listed = inventory(&mut client, session.id).await;
    let run = user_turn(&mut client, &session, "hello").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let index = history(&mut client, session.active_branch)
        .await
        .into_iter()
        .filter_map(|node| match node.payload {
            NodePayload::SystemPatch(patch) => patch
                .sections
                .into_iter()
                .find(|(name, _)| name == "skills")
                .and_then(|(_, text)| Some(text?.as_inline()?.to_owned())),
            _ => None,
        })
        .next_back()
        .expect("the turn checkpoints its skill index");
    let offered: Vec<Value> = serde_json::from_str(index.rsplit("\n\n").next().unwrap()).unwrap();
    let kinds: Vec<_> = offered
        .iter()
        .map(|skill| skill["source"]["kind"].as_str().unwrap().to_owned())
        .collect();
    let offered: Vec<_> = offered
        .iter()
        .map(|skill| {
            (
                skill["name"].as_str().unwrap().to_owned(),
                PathBuf::from(skill["path"].as_str().unwrap()),
            )
        })
        .collect();
    let invocable: Vec<_> = listed
        .skills
        .iter()
        .filter(|skill| skill.model_invocable)
        .map(|skill| {
            let path = PathBuf::from(&skill.path);
            let location = if path.starts_with("~") || skill.path.starts_with("quip-resource://") {
                path
            } else {
                fs::canonicalize(path).unwrap()
            };
            (skill.name.clone(), location)
        })
        .collect();
    assert_eq!(invocable, offered);
    // Each user source is offered, in discovery's order, then the project
    // roots, ahead of any source that turns search last. The index names a
    // user root's kind only.
    let names: Vec<_> = offered.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names[..6],
        ["notes", "agents", "edit", "review", "docs", "local"]
    );
    assert_eq!(
        kinds[..6],
        [
            "user",
            "user",
            "codex",
            "claude",
            "claude_plugin",
            "project"
        ]
    );
    let local = listed
        .skills
        .iter()
        .find(|skill| skill.name == "local")
        .unwrap();
    assert_eq!(local.scope, ResourceScope::Project);
    // A skill the model may not invoke is loaded only by hand, and the
    // inventory lists it for the `skill:` commands.
    assert!(
        listed
            .skills
            .iter()
            .any(|skill| skill.name == "manual" && !skill.model_invocable)
    );
    provider.finish().await;
    drop(client);
    daemon.stop().await;
}

/// The user roots and the chat's project roots, an `.agents/skills` in the
/// working directory and in each ancestor up to the Git root: the inventory
/// lists a project skill as `project`, a project skill a user skill shadows
/// as a collision, and `/skill:` sends either.
#[tokio::test]
async fn project_and_legacy_user_skills_are_listed_with_their_scope_and_expand() {
    let f = Fixture::new();
    let home = f.paths.config.parent().unwrap().join("home");
    let repo = f.cwd.parent().unwrap();
    fs::create_dir(repo.join(".git")).unwrap();
    let notes = f.paths.config.join("skills/notes.md");
    write(
        &notes,
        "---\nname: notes\ndescription: Take notes\n---\nNote it.",
    );
    skill(
        &home,
        &compat_agent_skills("legacy"),
        "name: legacy\ndescription: From the compatible agent directory",
    );
    let edit = user_skill(&home, ".codex/skills/edit", "name: edit\ndescription: Edit");
    let shadowed = skill(
        &f.cwd,
        &compat_project_skills("edit"),
        "name: edit\ndescription: Project edit",
    );
    let local = skill(
        &f.cwd,
        ".agents/skills/local",
        "name: local\ndescription: Local",
    );
    let ancestor = skill(
        repo,
        ".agents/skills/ancestor",
        "name: ancestor\ndescription: Up",
    );
    let (daemon, mut client, _listener) = inference_daemon(&f).await;
    let session = f
        .session_with_environment(&mut client, vec![("HOME".into(), home.into())])
        .await;
    let resources = inventory(&mut client, session.id).await;
    // The daemon names its config directory by its canonical path.
    let notes = fs::canonicalize(&f.paths.config)
        .unwrap()
        .join("skills/notes.md")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        own_skills(&resources.skills)
            .iter()
            .map(|skill| (skill.name.as_str(), skill.path.as_str(), skill.scope))
            .collect::<Vec<_>>(),
        [
            ("notes", notes.as_str(), ResourceScope::User),
            (
                "legacy",
                "quip-resource://agent/skills/legacy/SKILL.md",
                ResourceScope::User
            ),
            ("edit", edit.as_str(), ResourceScope::User),
            ("local", local.as_str(), ResourceScope::Project),
            ("ancestor", ancestor.as_str(), ResourceScope::Project),
        ]
    );
    assert_eq!(
        resources.skill_diagnostics,
        [ResourceDiagnostic {
            severity: DiagnosticSeverity::Warning,
            path: Some(shadowed.clone()),
            message: "name \"edit\" collision".into(),
            collision: Some(ResourceCollision {
                name: "edit".into(),
                winner_path: edit.clone(),
                loser_path: shadowed,
            }),
        }]
    );
    assert_eq!(
        expand(&mut client, session.id, "/skill:local go").await,
        Ok(Some(expected_block("local", &local, "body", "go")))
    );
    assert_eq!(
        expand(&mut client, session.id, "/skill:notes").await,
        Ok(Some(expected_block("notes", &notes, "Note it.", "")))
    );
    assert_eq!(
        expand(&mut client, session.id, "/skill:edit").await,
        Ok(Some(expected_block("edit", &edit, "body", "")))
    );
    drop(client);
    daemon.stop().await;
}

/// The skills the model was offered in `request`: each one's name, source
/// kind and advertised file location.
fn offered_skills(request: &Value) -> Vec<(String, String, PathBuf)> {
    let system = super::settings::system(request);
    let (_, index) = system
        .split_once("rediscovery at a turn boundary.\n\n")
        .expect("the request offers skills");
    let index: Vec<Value> = serde_json::Deserializer::from_str(index)
        .into_iter()
        .next()
        .expect("the skill index")
        .unwrap();
    index
        .iter()
        .map(|skill| {
            (
                skill["name"].as_str().unwrap().to_owned(),
                skill["source"]["kind"].as_str().unwrap().to_owned(),
                PathBuf::from(skill["path"].as_str().unwrap()),
            )
        })
        .collect()
}

/// A folder's project skill and a user's skill of the same name: the user's
/// keeps the name until a trust decision trusts the folder, and from the
/// next turn on the project's replaces it, in the model's index, the
/// listing and `/skill:`, until the folder is no longer trusted.
#[tokio::test]
async fn a_trusted_folders_project_skill_replaces_the_users_from_the_next_turn() {
    use super::project_trust::{choose, quiet_turn, trust_view};

    let f = Fixture::new();
    let home = f.paths.config.parent().unwrap().join("home");
    let user = user_skill(&home, ".codex/skills/edit", "name: edit\ndescription: Edit");
    let project = f.cwd.join(".agents/skills/edit/SKILL.md");
    write(
        &project,
        "---\nname: edit\ndescription: Edit here\n---\nThe project's way.",
    );
    let project = project.to_string_lossy().into_owned();
    fs::create_dir(f.cwd.join(".git")).unwrap();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = f.start(&endpoint).await;
    let session = f
        .session_with_environment(
            &mut client,
            vec![
                ("HOME".into(), home.into_os_string()),
                ("SHELL".into(), "/bin/sh".into()),
                ("PATH".into(), "/usr/bin:/bin".into()),
            ],
        )
        .await;
    let edit = |request: &Value| {
        offered_skills(request)
            .into_iter()
            .find(|(name, _, _)| name == "edit")
            .map(|(_, kind, path)| (kind, path))
            .expect("the model is offered edit")
    };
    let canonical = |path: &str| fs::canonicalize(path).unwrap();
    // The inventory's `edit`, and the copy listed as its collision.
    let listed = |inventory: ResourceInventory| {
        let edit = inventory
            .skills
            .iter()
            .find(|skill| skill.name == "edit")
            .map(|skill| (skill.path.clone(), skill.scope))
            .unwrap();
        let collision = inventory
            .skill_diagnostics
            .iter()
            .find_map(|diagnostic| diagnostic.collision.clone())
            .map(|collision| (collision.winner_path, collision.loser_path))
            .unwrap();
        (edit, collision)
    };

    // Until the folder is trusted, the user's skill keeps the name.
    assert_eq!(
        edit(&quiet_turn(&listener, &mut client, &session).await),
        ("codex".to_owned(), PathBuf::from(&user))
    );
    let users = (
        (user.clone(), ResourceScope::User),
        (user.clone(), project.clone()),
    );
    assert_eq!(listed(inventory(&mut client, session.id).await), users);
    assert_eq!(
        expand(&mut client, session.id, "/skill:edit").await,
        Ok(Some(expected_block("edit", &user, "body", "")))
    );

    // A folder with no executables has nothing to ask about, but a saved
    // decision trusts it, and the project's skill takes the name from the
    // next turn and the next listing on.
    let view = trust_view(&mut client, session.id).await;
    assert_eq!(view.prompt, None);
    let trusted = choose(&mut client, &view, ProjectTrustChoice::Trust).await;
    assert!(trusted.effective_trusted);
    assert_eq!(
        edit(&quiet_turn(&listener, &mut client, &session).await),
        ("project".to_owned(), canonical(&project))
    );
    assert_eq!(
        listed(inventory(&mut client, session.id).await),
        (
            (project.clone(), ResourceScope::Project),
            (project.clone(), user.clone()),
        )
    );
    assert_eq!(
        expand(&mut client, session.id, "/skill:edit").await,
        Ok(Some(expected_block(
            "edit",
            &project,
            "The project's way.",
            ""
        )))
    );

    // Not trusting it any more gives the name back to the user's skill.
    let untrusted = choose(&mut client, &trusted, ProjectTrustChoice::Untrust).await;
    assert!(!untrusted.effective_trusted);
    assert_eq!(listed(inventory(&mut client, session.id).await), users);
    assert_eq!(
        edit(&quiet_turn(&listener, &mut client, &session).await),
        ("codex".to_owned(), PathBuf::from(&user))
    );
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn extensions_are_listed_only_in_chats_where_they_may_launch() {
    let f = Fixture::new();
    let store = settings_with_extensions(&f, Vec::new());
    let (_provider, endpoint) = listener().await;
    let saved = store.load().unwrap();
    let mut settings = saved.settings;
    settings.execution = ExecutionSettings::ExternalQwen(ExternalQwenSettings {
        endpoint,
        model: "fixture-qwen".into(),
        ..ExternalQwenSettings::default()
    });
    settings.agents.permissions.shell = false;
    let restricted = store.update(&saved.stamp, settings).unwrap();
    let config = restricted
        .settings
        .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
        .unwrap();
    let (daemon, mut client) = f.start_config(config).await;
    let root = f.session(&mut client).await;
    let response = ask(
        &mut client,
        ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: Some(root.id),
            cwd: f.cwd.to_str().unwrap().into(),
            name: "child".into(),
            environment: root.environment,
            tools: None,
        }))),
    )
    .await;
    let CommandResult::Session(child) = command(response).result else {
        panic!("expected the child chat");
    };
    let names = |inventory: ResourceInventory| {
        inventory
            .extensions
            .into_iter()
            .map(|extension| extension.name)
            .collect::<Vec<_>>()
    };
    // A root under restricted agent permissions runs no extension, and a
    // child never does.
    assert!(names(inventory(&mut client, root.id).await).is_empty());
    assert!(names(inventory(&mut client, child.id).await).is_empty());

    // Widened permissions apply at the next inventory, to the root only.
    let mut widened = restricted.settings;
    widened.agents.permissions = AgentPermissions::FULL;
    store.update(&restricted.stamp, widened).unwrap();
    assert_eq!(names(inventory(&mut client, root.id).await), ["notes"]);
    assert!(names(inventory(&mut client, child.id).await).is_empty());
    drop(client);
    daemon.stop().await;

    // A daemon without inference runs no extension.
    let (daemon, mut client) = f.start_config(None).await;
    assert!(names(inventory(&mut client, root.id).await).is_empty());
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn invalid_settings_leave_an_inventory_that_names_their_error() {
    let f = Fixture::new();
    let home = f.paths.config.parent().unwrap().join("home");
    let edit = user_skill(&home, ".codex/skills/edit", "name: edit\ndescription: Edit");
    write(&f.cwd.join(".quip/prompts/local.md"), "local body");
    write(&home.join("extra prompts/extra.md"), "extra body");
    settings_with_extensions(&f, vec!["~/extra prompts".into()]);
    let (daemon, mut client, _listener) = inference_daemon(&f).await;
    let session = f
        .session_with_environment(&mut client, vec![("HOME".into(), home.into())])
        .await;
    let names = |inventory: &ResourceInventory| {
        inventory
            .templates
            .iter()
            .map(|template| (template.name.clone(), template.scope))
            .collect::<Vec<_>>()
    };
    let valid = inventory(&mut client, session.id).await;
    assert_eq!(
        names(&valid),
        [
            ("extra".into(), Some(ResourceScope::User)),
            ("local".into(), Some(ResourceScope::Project)),
        ]
    );
    assert!(valid.context_diagnostics.is_empty() && valid.diagnostics.is_empty());
    assert_eq!(valid.extensions.len(), 1);

    break_settings(&f);
    let broken = inventory(&mut client, session.id).await;
    // The prompt_paths template and the extension go; the skills turns use stay.
    assert_eq!(
        names(&broken),
        [("local".into(), Some(ResourceScope::Project))]
    );
    assert!(broken.extensions.is_empty());
    let [kept] = own_skills(&broken.skills) else {
        panic!("{:?}", broken.skills);
    };
    assert_eq!(kept.path, edit);
    let [error] = &broken.context_diagnostics[..] else {
        panic!("{:?}", broken.context_diagnostics);
    };
    assert_eq!(error.severity, DiagnosticSeverity::Error);
    assert_eq!(error.path, None);
    assert!(
        error
            .message
            .starts_with("settings.toml error: invalid settings"),
        "{}",
        error.message
    );
    assert_eq!(broken.diagnostics, std::slice::from_ref(&error.message));
    // Expansion still refuses, since a prompt_paths template would otherwise
    // reach the model as plain text.
    assert!(matches!(
        client
            .request(ClientAction::ExpandPromptTemplate {
                session_id: session.id,
                input: "/local".into(),
                templates_only: false,
            })
            .await,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::InvalidRequest,
            ..
        }))
    ));
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn a_daemon_without_inference_lists_the_skills_its_settings_file_names() {
    let f = Fixture::new();
    let home = f.paths.config.parent().unwrap().join("home");
    skill(&home, ".codex/skills/edit", "name: edit\ndescription: Edit");
    let review = user_skill(
        &home,
        ".claude/skills/review",
        "name: review\ndescription: Review",
    );
    skill(
        &home,
        ".agents/skills/agents",
        "name: agents\ndescription: Agents",
    );
    let local = f.cwd.join(".agents/skills/local/SKILL.md");
    write(&local, "---\nname: local\ndescription: Local\n---\nbody");
    let mut settings = Settings::default();
    settings.skills.codex = false;
    settings.skills.user = false;
    let store = SettingsStore::open(&f.paths.config).unwrap();
    let saved = store.initialize(settings.clone()).unwrap();
    let (daemon, mut client) = f.start_config(None).await;
    let session = f
        .session_with_environment(&mut client, vec![("HOME".into(), home.into())])
        .await;
    let listed = |resources: &ResourceInventory| {
        resources
            .skills
            .iter()
            .map(|skill| (skill.name.clone(), skill.path.clone(), skill.scope))
            .collect::<Vec<_>>()
    };
    let resources = inventory(&mut client, session.id).await;
    let local = local.to_string_lossy().into_owned();
    assert_eq!(
        listed(&resources),
        [
            ("review".into(), review.clone(), ResourceScope::User),
            ("local".into(), local.clone(), ResourceScope::Project),
        ]
    );
    // The file's switches decide each read.
    settings.skills.user = true;
    settings.skills.project = false;
    store.update(&saved.stamp, settings).unwrap();
    let resources = inventory(&mut client, session.id).await;
    assert_eq!(
        resources
            .skills
            .iter()
            .map(|skill| skill.name.as_str())
            .collect::<Vec<_>>(),
        ["agents", "review"]
    );
    // Without inference there are no last valid values to fall back on.
    break_settings(&f);
    let resources = inventory(&mut client, session.id).await;
    assert!(resources.skills.is_empty());
    assert_eq!(resources.context_diagnostics.len(), 1);
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn skill_warnings_past_discoverys_limit_are_counted() {
    let f = Fixture::new();
    let home = f.paths.config.parent().unwrap().join("home");
    for index in 0..130 {
        skill(
            &home,
            &format!(".codex/skills/broken-{index:03}"),
            "name: broken",
        );
    }
    let (daemon, mut client, _listener) = inference_daemon(&f).await;
    let session = f
        .session_with_environment(&mut client, vec![("HOME".into(), home.into())])
        .await;
    let resources = inventory(&mut client, session.id).await;
    assert_eq!(resources.skill_diagnostics.len(), 129);
    let note = resources.skill_diagnostics.last().unwrap();
    assert_eq!(note.path, None);
    assert_eq!(note.message, "2 more warnings were left out.");
    drop(client);
    daemon.stop().await;
}

/// What the daemon answers a `/skill:` command or template with.
async fn expand(
    client: &mut Client,
    session_id: SessionId,
    input: &str,
) -> Result<Option<String>, ProtocolError> {
    expansion(client, session_id, input, false).await
}

/// What the daemon answers `input` with, as a template only when
/// `templates_only` is set.
async fn expansion(
    client: &mut Client,
    session_id: SessionId,
    input: &str,
    templates_only: bool,
) -> Result<Option<String>, ProtocolError> {
    let request = ClientAction::ExpandPromptTemplate {
        session_id,
        input: input.into(),
        templates_only,
    };
    match bounded(client.request(request)).await {
        Ok(ServerResult::ExpandedPrompt(text)) => Ok(text),
        Err(RuntimeError::Remote(error)) => Err(error),
        other => panic!("expected a prompt expansion, got {other:?}"),
    }
}

/// The block for `/skill:<name> <args>`, naming the file where discovery
/// found it and that file's directory.
fn expected_block(name: &str, location: &str, body: &str, args: &str) -> String {
    let directory = std::path::Path::new(location).parent().unwrap().display();
    let block = format!(
        "<skill name=\"{name}\" location=\"{location}\">\nReferences are relative to {directory}.\n\n{body}\n</skill>"
    );
    if args.is_empty() {
        block
    } else {
        format!("{block}\n\n{args}")
    }
}

#[tokio::test]
async fn skill_commands_expand_to_their_block_before_templates() {
    let f = Fixture::new();
    let home = f.paths.config.parent().unwrap().join("home");
    let fixture = home.join(".codex/skills/fixture/SKILL.md");
    write(
        &fixture,
        "\u{feff}---\r\nname: fixture\r\ndescription: Fixture\r\n---\r\n\r\nUse the fixture.\r\nThen stop.\r\n",
    );
    let manual = user_skill(
        &home,
        ".claude/skills/manual",
        "name: manual\ndescription: By hand only\ndisable-model-invocation: true",
    );
    // The skill shadows a template of the same command, and a template named
    // after a missing skill still expands.
    write(
        &f.cwd.join(".quip/prompts/skill:fixture.md"),
        "template body",
    );
    write(
        &f.cwd.join(".quip/prompts/skill:other.md"),
        "other template $1",
    );
    let (daemon, mut client, _listener) = inference_daemon(&f).await;
    let session = f
        .session_with_environment(&mut client, vec![("HOME".into(), home.into())])
        .await;
    let fixture = "~/.codex/skills/fixture/SKILL.md";
    let body = "Use the fixture.\nThen stop.";
    assert_eq!(
        expand(&mut client, session.id, "/skill:fixture do it").await,
        Ok(Some(expected_block("fixture", fixture, body, "do it")))
    );
    // Arguments are trimmed as JavaScript trims.
    assert_eq!(
        expand(&mut client, session.id, "/skill:fixture \u{3000}do\n it\t").await,
        Ok(Some(expected_block("fixture", fixture, body, "do\n it")))
    );
    assert_eq!(
        expand(&mut client, session.id, "/skill:fixture").await,
        Ok(Some(expected_block("fixture", fixture, body, "")))
    );
    // A tab stays part of the name, which no skill has, and the templates
    // split at any whitespace.
    assert_eq!(
        expand(&mut client, session.id, "/skill:fixture\tdo it").await,
        Ok(Some("template body".into()))
    );
    // A skill the model may not load is still the user's to send.
    assert_eq!(
        expand(&mut client, session.id, "/skill:manual").await,
        Ok(Some(expected_block("manual", &manual, "body", "")))
    );
    assert_eq!(
        expand(&mut client, session.id, "/skill:other first").await,
        Ok(Some("other template first".into()))
    );
    for unknown in ["/skill:missing now", "/skill:", "/skill: fixture"] {
        assert_eq!(expand(&mut client, session.id, unknown).await, Ok(None));
    }
    // The block and its arguments must fit one stored message, as a
    // template's expansion must.
    let args = "a".repeat(MAX_STORED_TEXT_BYTES - 64);
    assert_eq!(
        expand(&mut client, session.id, &format!("/skill:fixture {args}")).await,
        Err(ProtocolError::new(
            ErrorCode::InvalidRequest,
            "expanded skill command exceeds its byte limit"
        ))
    );
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn a_skill_that_cannot_be_read_answers_with_the_reason() {
    let f = Fixture::new();
    let home = f.paths.config.parent().unwrap().join("home");
    // Discovery reads only the frontmatter, so both files are offered. One
    // is over the skill byte limit, so loading it fails.
    let header = "---\nname: broken\ndescription: Broken\n---\n";
    write(
        &home.join(".codex/skills/broken/SKILL.md"),
        &format!("{header}{}", "x".repeat(2 * 1024 * 1024)),
    );
    // A body that is not UTF-8 is read with U+FFFD in place of each invalid
    // byte here, and the block is sent.
    let bytes = home.join(".codex/skills/bytes/SKILL.md");
    fs::create_dir_all(bytes.parent().unwrap()).unwrap();
    fs::write(
        &bytes,
        b"---\nname: bytes\ndescription: Bytes\n---\n\xff\xfe body\n",
    )
    .unwrap();
    let (daemon, mut client, _listener) = inference_daemon(&f).await;
    let session = f
        .session_with_environment(&mut client, vec![("HOME".into(), home.into())])
        .await;
    assert_eq!(
        expand(&mut client, session.id, "/skill:broken now").await,
        Err(ProtocolError::new(
            ErrorCode::InvalidRequest,
            "Skill \"broken\" could not be loaded: skill body exceeds its byte limit"
        ))
    );
    assert_eq!(
        expand(&mut client, session.id, "/skill:bytes now").await,
        Ok(Some(expected_block(
            "bytes",
            "~/.codex/skills/bytes/SKILL.md",
            "\u{fffd}\u{fffd} body",
            "now"
        )))
    );
    assert!(skill_block::is_skill_load_error(
        "broken",
        &expand(&mut client, session.id, "/skill:broken")
            .await
            .unwrap_err()
            .message
    ));
    // The command then expands as a template, which a client asks for
    // with `templates_only`. A template named after the skill expands only
    // then, and a skill that can be read does not expand at all.
    write(
        &f.cwd.join(".quip/prompts/skill:broken.md"),
        "template for $1",
    );
    write(
        &f.cwd.join(".quip/prompts/skill:bytes.md"),
        "bytes template",
    );
    assert!(
        expand(&mut client, session.id, "/skill:broken now")
            .await
            .is_err()
    );
    for (input, expanded) in [
        ("/skill:broken now", Some("template for now")),
        ("/skill:bytes now", Some("bytes template")),
        ("/skill:missing now", None),
    ] {
        assert_eq!(
            expansion(&mut client, session.id, input, true).await,
            Ok(expanded.map(str::to_owned)),
            "{input}"
        );
    }
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn skill_commands_find_only_the_skills_the_chats_turns_would() {
    let f = Fixture::new();
    let home = f.paths.config.parent().unwrap().join("home");
    let edit = user_skill(&home, ".codex/skills/edit", "name: edit\ndescription: Edit");
    let review = user_skill(
        &home,
        ".claude/skills/review",
        "name: review\ndescription: Review",
    );
    let mut settings = Settings::default();
    settings.skills.codex = false;
    settings.skills.disabled_skills = vec!["review".into()];
    let store = SettingsStore::open(&f.paths.config).unwrap();
    let snapshot = store.initialize(settings).unwrap();
    // Without inference, the settings file decides, read at each command.
    let (daemon, mut client) = f.start_config(None).await;
    let session = f
        .session_with_environment(&mut client, vec![("HOME".into(), home.clone().into())])
        .await;
    for name in ["edit", "review"] {
        assert_eq!(
            expand(&mut client, session.id, &format!("/skill:{name}")).await,
            Ok(None)
        );
    }
    let mut settings = snapshot.settings.clone();
    settings.skills.codex = true;
    settings.skills.disabled_skills.clear();
    store.update(&snapshot.stamp, settings).unwrap();
    assert_eq!(
        expand(&mut client, session.id, "/skill:edit").await,
        Ok(Some(expected_block("edit", &edit, "body", "")))
    );
    assert_eq!(
        expand(&mut client, session.id, "/skill:review").await,
        Ok(Some(expected_block("review", &review, "body", "")))
    );
    // A chat without a captured HOME has no global skills.
    let homeless = f.session(&mut client).await;
    assert_eq!(
        expand(&mut client, homeless.id, "/skill:edit").await,
        Ok(None)
    );
    drop(client);
    daemon.stop().await;

    // With inference, the daemon's own skill settings decide, also while the
    // settings file is invalid, and a name no skill has then reaches the
    // templates, which need valid settings.
    let inference = |enabled: bool| async move {
        let (listener, endpoint) = listener().await;
        let mut config = ExecutionConfig::qwen(
            &endpoint,
            "fixture",
            std::env::current_exe().unwrap(),
            65_536,
            4096,
        )
        .unwrap();
        config.skill_settings.enabled = enabled;
        config.skill_settings.claude = false;
        (listener, config)
    };
    let (listener, config) = inference(true).await;
    let (daemon, mut client) = f.start_config(Some(config)).await;
    break_settings(&f);
    assert_eq!(
        expand(&mut client, session.id, "/skill:edit").await,
        Ok(Some(expected_block("edit", &edit, "body", "")))
    );
    assert!(matches!(
        expand(&mut client, session.id, "/skill:review").await,
        Err(ProtocolError {
            code: ErrorCode::InvalidRequest,
            ..
        })
    ));
    drop(client);
    daemon.stop().await;
    drop(listener);

    // With skills off, every `/skill:` command reaches the templates.
    fs::remove_file(f.paths.config.join("settings.toml")).unwrap();
    let (listener, config) = inference(false).await;
    let (daemon, mut client) = f.start_config(Some(config)).await;
    assert_eq!(
        expand(&mut client, session.id, "/skill:edit").await,
        Ok(None)
    );
    drop(client);
    daemon.stop().await;
    drop(listener);
}

/// With live settings, a saved `[skills]` reaches the inventory as it reaches
/// the chat's next turn, without a restart.
#[tokio::test]
async fn the_inventory_follows_saved_skill_settings_as_the_next_turn_does() {
    use super::settings::{stop, system, turn};
    use quip_runtime::{ServeOptions, SettingsBaseline};

    let (listener, endpoint) = listener().await;
    let f = Fixture::new();
    let home = f.paths.config.parent().unwrap().join("home");
    skill(
        &home,
        ".codex/skills/edit",
        "name: edit\ndescription: Edit prose",
    );
    let store = SettingsStore::open(&f.paths.config).unwrap();
    let mut saved = Settings::default();
    saved.skills.codex = false;
    let startup = store.initialize(saved.clone()).unwrap();
    let mut config = ExecutionConfig::qwen(
        &endpoint,
        "fixture",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.skill_settings = saved.skills.skill_settings();
    let (daemon, mut client) = f
        .start_options(ServeOptions {
            execution: Some(config),
            settings: Some(SettingsBaseline::new(
                store.clone(),
                Some(startup.clone()),
                startup.settings.clone(),
            )),
            ..ServeOptions::default()
        })
        .await;
    let session = f
        .session_with_environment(
            &mut client,
            vec![
                ("HOME".into(), home.into_os_string()),
                ("SHELL".into(), "/bin/sh".into()),
            ],
        )
        .await;
    let lists_edit =
        |inventory: &ResourceInventory| inventory.skills.iter().any(|skill| skill.name == "edit");
    assert!(!lists_edit(&inventory(&mut client, session.id).await));

    saved.skills.codex = true;
    store.update(&startup.stamp, saved).unwrap();
    assert!(lists_edit(&inventory(&mut client, session.id).await));
    let run = turn(&mut client, &session, "after the save").await;
    let (mut stream, body) = request(&listener).await;
    assert!(system(&body).contains("\"name\":\"edit\""), "{body}");
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn a_launch_is_private_to_its_connections_and_replaced_on_the_next_ordinary_turn() {
    let f = Fixture::new();
    let home = f.paths.state.parent().unwrap().join("hidden-home");
    let tools = home.join("hidden-override");
    let skill = tools.join("single.md");
    let template = tools.join("review.md");
    write(
        &skill,
        "---\nname: single\ndescription: One skill\n---\nSelected skill",
    );
    write(&template, "Selected $1");
    write(&f.cwd.join("AGENTS.md"), "ordinary-instructions");
    write(&f.cwd.join(".quip/APPEND_SYSTEM.md"), "ordinary-addendum");
    write(&f.cwd.join(".quip/prompts/local.md"), "ordinary-template");
    write(&f.paths.config.join("SYSTEM.md"), "ordinary-base");
    write(&f.paths.config.join("APPEND_SYSTEM.md"), "global-append");
    let (daemon, mut ordinary, listener) = inference_daemon(&f).await;
    let settings_path = f.paths.config.join("settings.toml");
    let settings_before = fs::read(&settings_path).ok();
    let mut paths = f.paths.clone();
    paths.launch = LaunchResources {
        no_skills: true,
        skills: vec![skill],
        no_prompt_templates: true,
        templates: vec![template],
        no_context_files: true,
        system_prompt: Some("selected-base".into()),
        append_system_prompt: "selected-first\n\nselected-last".into(),
        ..Default::default()
    }
    .into();
    let mut owner = bounded(Client::connect(&paths)).await.unwrap();
    let session = f
        .session_with_environment(
            &mut owner,
            vec![
                ("HOME".into(), home.into_os_string()),
                ("CODEX_HOME".into(), tools.into_os_string()),
                ("SHELL".into(), "/bin/sh".into()),
            ],
        )
        .await;
    let id = session.id;
    let selected = inventory(&mut owner, id).await;
    assert_eq!(selected.skills.len(), 1);
    assert_eq!(selected.skills[0].scope, ResourceScope::Path);
    assert_eq!(selected.skills[0].path, "quip-resource://codex/single.md");
    assert_eq!(selected.templates.len(), 1);
    assert_eq!(selected.templates[0].scope, Some(ResourceScope::Path));
    assert_eq!(
        selected.templates[0].path,
        "quip-resource://codex/review.md"
    );
    assert_eq!(
        expand(&mut owner, id, "/review now")
            .await
            .unwrap()
            .as_deref(),
        Some("Selected now")
    );
    let block = expand(&mut owner, id, "/skill:single")
        .await
        .unwrap()
        .unwrap();
    assert!(block.contains("quip-resource://codex/single.md"));
    assert!(block.contains("Selected skill"));
    assert_eq!(
        expand(&mut ordinary, id, "/review now").await.unwrap(),
        None
    );
    assert_eq!(
        expand(&mut ordinary, id, "/local")
            .await
            .unwrap()
            .as_deref(),
        Some("ordinary-template")
    );

    // A second socket from this invocation gets its own handshake. A
    // connected client cannot silently change the selection mid-chat.
    drop(owner);
    let mut reconnected = bounded(Client::connect(&paths)).await.unwrap();
    assert_eq!(inventory(&mut reconnected, id).await, selected);
    assert!(matches!(
        reconnected
            .request(ClientAction::SetLaunchResources(Box::default()))
            .await,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::InvalidRequest,
            ..
        }))
    ));
    let ServerResult::ResourcesReloaded(reload) = ask(
        &mut reconnected,
        ClientAction::ReloadSessionResources { session_id: id },
    )
    .await
    else {
        panic!("expected reload");
    };
    assert_eq!(reload.inventory, selected);

    let request = super::project_trust::quiet_turn(&listener, &mut reconnected, &session).await;
    let mut rest = request["messages"][0]["content"].as_str().unwrap();
    for marker in [
        "selected-base",
        "global-append",
        "selected-first",
        "selected-last",
    ] {
        rest = rest.split_once(marker).expect("ordered system prompts").1;
    }
    let public = serde_json::to_string(&(request, selected, block)).unwrap();
    for excluded in [
        "hidden-home",
        "hidden-override",
        "ordinary-base",
        "ordinary-instructions",
        "ordinary-addendum",
    ] {
        assert!(!public.contains(excluded));
    }
    let resumed = super::project_trust::quiet_turn(&listener, &mut ordinary, &session).await;
    let system = resumed["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("ordinary-base") && system.contains("ordinary-instructions"));
    assert!(!system.contains("selected-base") && !system.contains("selected-first"));
    assert!(system.contains("ordinary-addendum"));
    assert_eq!(fs::read(settings_path).ok(), settings_before);

    // An unrelated broken file cannot suppress an explicit-only template.
    break_settings(&f);
    assert!(expand(&mut ordinary, id, "/local").await.is_err());
    assert_eq!(
        expand(&mut reconnected, id, "/review after")
            .await
            .unwrap()
            .as_deref(),
        Some("Selected after")
    );
    daemon.stop().await;
}

#[tokio::test]
async fn a_launch_over_the_effective_root_budget_never_accepts_the_prompt() {
    let f = Fixture::new();
    let home = f.paths.state.parent().unwrap().join("home");
    let explicit = home.join("single.md");
    write(
        &explicit,
        "---\nname: single\ndescription: One skill\n---\nSelected skill",
    );
    let (listener, endpoint) = listener().await;
    let mut config = ExecutionConfig::qwen(
        &endpoint,
        "fixture",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.skill_settings = quip_tools::skills::SkillSettings {
        additional_dirs: vec![explicit.clone()],
        user: false,
        codex: false,
        claude: true,
        claude_plugins: true,
        project: false,
        builtin: false,
        ..Default::default()
    };
    config.skill_limits.max_roots = 3;
    let (daemon, mut ordinary) = f.start_config(Some(config)).await;
    let session = f
        .session_with_environment(
            &mut ordinary,
            vec![
                ("HOME".into(), home.clone().into_os_string()),
                ("SHELL".into(), "/bin/sh".into()),
            ],
        )
        .await;
    let before = history(&mut ordinary, session.active_branch).await.len();
    // A configured additional path still needs SKILL.md. Supplying it
    // explicitly opts into standalone Markdown for that launch only.
    assert!(inventory(&mut ordinary, session.id).await.skills.is_empty());
    let mut paths = f.paths.clone();
    paths.launch = LaunchResources {
        skills: vec![explicit.clone()],
        ..Default::default()
    }
    .into();
    let mut selected = bounded(Client::connect(&paths)).await.unwrap();
    assert_eq!(inventory(&mut selected, session.id).await.skills.len(), 1);

    // The enabled plugin pushes this launch over the configured limit.
    write(&home.join(".claude/plugins/installed_plugins.json"),
        &json!({"version":2, "plugins":{"demo":[{"scope":"user","installPath":home.join("demo")}]}}).to_string());
    let request = prompt(&session, 0);
    let refused = selected
        .request(ClientAction::StartTurn(Box::new(request.clone())))
        .await;
    assert!(matches!(
        refused,
        Err(RuntimeError::Remote(ProtocolError {
            code: ErrorCode::InvalidRequest,
            ..
        }))
    ));
    assert_eq!(
        history(&mut ordinary, session.active_branch).await.len(),
        before
    );
    // Retrying the exact request with suppression keeps the explicit file.
    paths.launch = LaunchResources {
        no_skills: true,
        skills: vec![explicit],
        ..Default::default()
    }
    .into();
    let mut limited = bounded(Client::connect(&paths)).await.unwrap();
    let run = receipt_run(&command(
        ask(
            &mut limited,
            ClientAction::StartTurn(Box::new(request.clone())),
        )
        .await,
    ));
    let (mut stream, _) = super::request(&listener).await;
    reply(
        &mut stream,
        &(delta(json!({"content":"done"}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut limited, run.id).await.state,
        RunState::Completed
    );
    // A replay must still return its original receipt through the client
    // whose current registry would reject an entirely new request.
    let replayed = receipt_run(&command(
        ask(&mut selected, ClientAction::StartTurn(Box::new(request))).await,
    ));
    assert_eq!(replayed.id, run.id);
    daemon.stop().await;
}
