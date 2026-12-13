use super::*;
use super::{mcp, mcp::*};

const TURN_RUNNING: &str = "MCP servers were not restarted because a turn is running. Run /reload again after it finishes.";

fn reload_action(session_id: SessionId) -> ClientAction {
    ClientAction::ReloadSessionResources { session_id }
}

async fn reload(client: &mut Client, session_id: SessionId) -> ResourceReload {
    let reply = ask(client, reload_action(session_id)).await;
    let ServerResult::ResourcesReloaded(reloaded) = reply else {
        panic!("expected the reloaded resources, got {reply:?}");
    };
    *reloaded
}

fn refused(result: Result<ServerResult, RuntimeError>, code: ErrorCode, expected: Option<&str>) {
    assert!(
        matches!(
            &result,
            Err(RuntimeError::Remote(ProtocolError { code: found, message, .. }))
                if *found == code && expected.is_none_or(|expected| message == expected)
        ),
        "{result:?}"
    );
}

fn write(path: &std::path::Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

async fn last_event(client: &mut Client) -> EventSequence {
    let ServerResult::Status { last_event, .. } = ask(client, ClientAction::Status).await else {
        panic!("expected the journal status");
    };
    last_event
}

#[tokio::test]
async fn a_reload_restarts_a_chats_mcp_servers_unless_a_turn_runs_there() {
    let fixture = Fixture::new();
    mcp::initialize(&fixture);
    let (provider, endpoint) = listener().await;
    let (asked, model_asked) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&provider).await;
        asked.send(()).unwrap();
        bounded(released).await.unwrap();
        reply(
            &mut stream,
            &(delta(json!({"content":"Done."}), json!("stop")) + "data: [DONE]\n\n"),
        )
        .await;
        vec![first]
    })));
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = mcp::chat(&fixture, &mut client, "reload").await;
    view(&mut client, session.id, CONNECT).await;
    assert_eq!(
        row(&settled(&mut client, session.id).await, "notes").state,
        McpConnectionState::Connected
    );
    let first = pids(&fixture);
    assert_eq!(first.len(), 1);

    // The chat's server stops, and its next connect starts a new one.
    let reloaded = reload(&mut client, session.id).await;
    assert_eq!(reloaded.mcp, McpReload::Restarted);
    exited(&first[0]).await;
    assert_eq!(
        row(&view(&mut client, session.id, LOOK).await, "notes").state,
        McpConnectionState::Starting
    );
    view(&mut client, session.id, CONNECT).await;
    assert_eq!(
        row(&settled(&mut client, session.id).await, "notes").state,
        McpConnectionState::Connected
    );
    let second = pids(&fixture);
    assert_eq!(second.len(), 2);
    assert_ne!(second[0], second[1]);

    // A running turn holds the chat's connections, so a reload leaves them
    // open and says why.
    let run = start_turn(&mut client, &session).await;
    bounded(model_asked).await.unwrap();
    let reloaded = reload(&mut client, session.id).await;
    assert_eq!(
        reloaded.mcp,
        McpReload::NotRestarted {
            reason: TURN_RUNNING.into()
        }
    );
    assert!(alive(&second[1]));
    assert_eq!(
        row(&view(&mut client, session.id, LOOK).await, "notes").state,
        McpConnectionState::Connected
    );
    release.send(()).unwrap();
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(provider.finish().await.len(), 1);
    assert_eq!(pids(&fixture), second);
    assert!(alive(&second[1]));
    daemon.stop().await;
}

#[tokio::test]
async fn a_reload_reads_the_chats_resources_again_also_with_invalid_settings() {
    let fixture = Fixture::new();
    let home = fixture.paths.config.parent().unwrap().join("home");
    let (_provider, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture
        .session_with_environment(&mut client, vec![("HOME".into(), home.clone().into())])
        .await;
    let before = reload(&mut client, session.id).await;
    assert_eq!(before.mcp, McpReload::Restarted);
    assert!(before.inventory.templates.is_empty());
    assert!(super::resources::own_skills(&before.inventory.skills).is_empty());

    // Resources added after the daemon started are listed by the next reload.
    write(
        &fixture.cwd.join(".quip/prompts/review.md"),
        "---\ndescription: Review a change\n---\nReview $1.",
    );
    write(
        &home.join(".codex/skills/edit/SKILL.md"),
        "---\nname: edit\ndescription: Edit prose.\n---\nbody",
    );
    let after = reload(&mut client, session.id).await;
    assert_eq!(after.inventory.templates.len(), 1);
    assert_eq!(after.inventory.templates[0].name, "review");
    let [edit] = super::resources::own_skills(&after.inventory.skills) else {
        panic!("{:?}", after.inventory.skills);
    };
    assert_eq!(edit.name, "edit");
    assert!(after.inventory.context_diagnostics.is_empty());

    // An invalid settings file does not fail the reload: the inventory names
    // the error and keeps the chat's own resources.
    fs::write(
        fixture.paths.config.join("settings.toml"),
        "schema_version = [",
    )
    .unwrap();
    let broken = reload(&mut client, session.id).await;
    assert_eq!(broken.mcp, McpReload::Restarted);
    let error = &broken.inventory.context_diagnostics[0];
    assert_eq!(error.severity, DiagnosticSeverity::Error);
    assert!(
        error.message.starts_with("settings.toml error: "),
        "{error:?}"
    );
    assert_eq!(broken.inventory.diagnostics[0], error.message);
    assert_eq!(broken.inventory.templates, after.inventory.templates);
    assert_eq!(broken.inventory.skills, after.inventory.skills);
    daemon.stop().await;
}

#[tokio::test]
async fn reloads_reach_only_chats_that_can_take_them_and_write_nothing() {
    let fixture = Fixture::new();
    let (_provider, endpoint) = listener().await;
    let deleted = |id: SessionId| {
        format!("This chat was deleted. Restore it with quip session unarchive {id}.")
    };
    for executor in [true, false] {
        let (daemon, mut client) = if executor {
            fixture.start(&endpoint).await
        } else {
            fixture.start_config(None).await
        };
        let root = fixture.session(&mut client).await;
        let response = ask(
            &mut client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: Some(root.id),
                cwd: fixture.cwd.to_str().unwrap().into(),
                name: "child".into(),
                environment: root.environment,
                tools: None,
            }))),
        )
        .await;
        let CommandResult::Session(child) = command(response).result else {
            panic!("expected the child chat");
        };
        write(&fixture.cwd.join(".quip/prompts/review.md"), "Review $1.");
        let before = last_event(&mut client).await;

        // Only a root chat of a daemon with inference runs MCP servers. Every
        // chat still gets its inventory.
        let reloaded = reload(&mut client, root.id).await;
        assert_eq!(
            reloaded.mcp,
            if executor {
                McpReload::Restarted
            } else {
                McpReload::Unavailable
            }
        );
        assert_eq!(reloaded.inventory.templates[0].name, "review");
        let reloaded = reload(&mut client, child.id).await;
        assert_eq!(reloaded.mcp, McpReload::Unavailable);
        assert_eq!(reloaded.inventory.templates[0].name, "review");
        assert_eq!(last_event(&mut client).await, before);

        // Unknown and deleted chats are refused as binding refuses them.
        refused(
            bounded(client.request(reload_action(SessionId::new()))).await,
            ErrorCode::NotFound,
            None,
        );
        let gone = fixture.session(&mut client).await;
        archive(&mut client, &gone).await.unwrap();
        let before_reloads = last_event(&mut client).await;
        refused(
            bounded(client.request(reload_action(gone.id))).await,
            ErrorCode::NotFound,
            Some(&deleted(gone.id)),
        );

        // An ephemeral chat reloads only from a connection bound to it, and
        // its reload writes nothing to the persistent journal.
        let mut owner = bounded(Client::connect(&fixture.paths)).await.unwrap();
        let CommandResult::Session(ephemeral) =
            command(ask(&mut owner, fixture.ephemeral_create()).await).result
        else {
            panic!("expected the ephemeral chat");
        };
        refused(
            bounded(client.request(reload_action(ephemeral.id))).await,
            ErrorCode::InvalidRequest,
            Some("bind the ephemeral session before sending commands"),
        );
        let reloaded = reload(&mut owner, ephemeral.id).await;
        assert_eq!(
            reloaded.mcp,
            if executor {
                McpReload::Restarted
            } else {
                McpReload::Unavailable
            }
        );
        assert_eq!(reloaded.inventory.templates[0].name, "review");
        assert_eq!(last_event(&mut client).await, before_reloads);
        refused(
            bounded(client.request(ClientAction::GetSession {
                session_id: ephemeral.id,
            }))
            .await,
            ErrorCode::NotFound,
            None,
        );
        archive(&mut owner, &ephemeral).await.unwrap();
        refused(
            bounded(owner.request(reload_action(ephemeral.id))).await,
            ErrorCode::NotFound,
            Some("This chat was deleted."),
        );
        assert_eq!(last_event(&mut client).await, before_reloads);
        drop(owner);
        daemon.stop().await;
    }
}

#[tokio::test]
async fn a_stopping_daemon_refuses_reloads() {
    let fixture = Fixture::new();
    let (_provider, endpoint) = listener().await;
    for executor in [true, false] {
        let (daemon, mut client) = if executor {
            fixture.start(&endpoint).await
        } else {
            fixture.start_config(None).await
        };
        let session = fixture.session(&mut client).await;
        let status = quip_runtime::lifecycle_status(&mut client).await.unwrap();
        let ticket = ShutdownTicket::new(&status, false);
        bounded(quip_runtime::prepare_shutdown(&mut client, &ticket))
            .await
            .unwrap();
        bounded(async {
            loop {
                let status = quip_runtime::lifecycle_status(&mut client).await.unwrap();
                if status.operation.unwrap().phase == ShutdownPhase::Prepared {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        refused(
            bounded(client.request(reload_action(session.id))).await,
            ErrorCode::Busy,
            None,
        );
        bounded(quip_runtime::abort_shutdown(&mut client, &ticket))
            .await
            .unwrap();
        reload(&mut client, session.id).await;
        daemon.stop().await;
    }
}

/// A connection other than the one that opened an ephemeral chat can bind it
/// only while the chat runs a turn. So until the daemon lets a terminal's side
/// connection bind an idle ephemeral chat, the terminal reads such a chat's
/// inventory, and reloads it, on the connection that holds the chat.
#[tokio::test]
async fn a_side_connection_reaches_an_ephemeral_chat_only_while_it_runs_a_turn() {
    let fixture = Fixture::new();
    // A turn holds the chat's MCP connections only when a server is enabled.
    mcp::initialize(&fixture);
    let (provider, endpoint) = listener().await;
    let (asked, model_asked) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&provider).await;
        asked.send(()).unwrap();
        bounded(released).await.unwrap();
        reply(
            &mut stream,
            &(delta(json!({"content":"Done."}), json!("stop")) + "data: [DONE]\n\n"),
        )
        .await;
        vec![first]
    })));
    let (daemon, mut side) = fixture.start(&endpoint).await;
    let mut owner = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let CommandResult::Session(ephemeral) =
        command(ask(&mut owner, fixture.ephemeral_create()).await).result
    else {
        panic!("expected the ephemeral chat");
    };
    let bind = ClientAction::BindSession {
        session_id: ephemeral.id,
    };
    let unknown = format!("session {} was not found", ephemeral.id);

    // An idle chat: a side connection can neither bind it, nor reload it,
    // nor read its inventory.
    refused(
        bounded(side.request(bind.clone())).await,
        ErrorCode::NotFound,
        Some(&unknown),
    );
    refused(
        bounded(side.request(reload_action(ephemeral.id))).await,
        ErrorCode::InvalidRequest,
        Some("bind the ephemeral session before sending commands"),
    );
    refused(
        bounded(side.request(ClientAction::GetSessionResources {
            session_id: ephemeral.id,
        }))
        .await,
        ErrorCode::NotFound,
        Some(&unknown),
    );
    // The connection that holds it can.
    assert_eq!(
        reload(&mut owner, ephemeral.id).await.mcp,
        McpReload::Restarted
    );
    assert!(matches!(
        ask(
            &mut owner,
            ClientAction::GetSessionResources {
                session_id: ephemeral.id
            }
        )
        .await,
        ServerResult::SessionResources(_)
    ));

    // While a turn runs, a side connection binds it and reloads it.
    let run = start_turn(&mut owner, &ephemeral).await;
    bounded(model_asked).await.unwrap();
    let mut watcher = bounded(Client::connect(&fixture.paths)).await.unwrap();
    assert!(matches!(
        ask(&mut watcher, bind.clone()).await,
        ServerResult::BoundSession { session, ephemeral: true } if session.id == ephemeral.id
    ));
    assert_eq!(
        reload(&mut watcher, ephemeral.id).await.mcp,
        McpReload::NotRestarted {
            reason: TURN_RUNNING.into()
        }
    );
    release.send(()).unwrap();
    assert_eq!(
        finished_run(&mut owner, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(provider.finish().await.len(), 1);

    // Once the turn ends, a connection that bound it meanwhile keeps it, and
    // a new one cannot bind it.
    assert_eq!(
        reload(&mut watcher, ephemeral.id).await.mcp,
        McpReload::Restarted
    );
    refused(
        bounded(side.request(bind)).await,
        ErrorCode::NotFound,
        Some(&unknown),
    );
    drop((owner, watcher));
    daemon.stop().await;

    // A daemon without inference binds it the same way.
    let (daemon, mut side) = fixture.start_config(None).await;
    let mut owner = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let CommandResult::Session(ephemeral) =
        command(ask(&mut owner, fixture.ephemeral_create()).await).result
    else {
        panic!("expected the ephemeral chat");
    };
    refused(
        bounded(side.request(ClientAction::BindSession {
            session_id: ephemeral.id,
        }))
        .await,
        ErrorCode::NotFound,
        Some(&format!("session {} was not found", ephemeral.id)),
    );
    refused(
        bounded(side.request(reload_action(ephemeral.id))).await,
        ErrorCode::InvalidRequest,
        Some("bind the ephemeral session before sending commands"),
    );
    assert_eq!(
        reload(&mut owner, ephemeral.id).await.mcp,
        McpReload::Unavailable
    );
    drop(owner);
    daemon.stop().await;
}

/// A daemon with inference started from saved settings, and the store they
/// came from, with `startup` saved first.
async fn live_daemon(
    fixture: &Fixture,
    endpoint: &str,
    startup: quip_runtime::Settings,
) -> (
    Daemon,
    Client,
    quip_runtime::SettingsStore,
    quip_runtime::SettingsSnapshot,
) {
    use quip_runtime::{ServeOptions, SettingsBaseline, SettingsStore};
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let startup = store.initialize(startup).unwrap();
    let mut config = ExecutionConfig::qwen(
        endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.custom_system_prompt = startup.settings.system_prompt.as_str().into();
    config.skill_settings = startup.settings.skills.skill_settings();
    let (daemon, client) = fixture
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
    (daemon, client, store, startup)
}

/// A chat whose captured HOME is empty, so only configured skill roots add
/// skills.
async fn empty_home_chat(fixture: &Fixture, client: &mut Client) -> Session {
    let home = fixture.paths.state.parent().unwrap().join("empty home");
    fs::create_dir_all(&home).unwrap();
    fixture
        .session_with_environment(
            client,
            vec![
                (OsString::from("HOME"), home.into_os_string()),
                (OsString::from("SHELL"), OsString::from("/bin/sh")),
            ],
        )
        .await
}

/// A reload reports the daemon's live settings with the inventory. A saved
/// prompt and skill directory need no restart, so nothing is pending, the
/// inventory lists the skill, and the next turn carries both.
#[tokio::test]
async fn a_reload_reports_live_settings_and_lists_what_the_next_turn_reads() {
    use super::settings::{stop, system, turn};
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client, store, startup) =
        live_daemon(&fixture, &endpoint, quip_runtime::Settings::default()).await;
    let session = empty_home_chat(&fixture, &mut client).await;
    let extra = fixture.paths.state.parent().unwrap().join("extra skills");
    write(
        &extra.join("reloaded/SKILL.md"),
        "---\nname: reloaded-skill\ndescription: Saved before the reload.\n---\nBody.\n",
    );
    let mut saved = startup.settings.clone();
    saved.system_prompt = "prompt-saved-before-reload".into();
    saved.skills.additional_dirs = vec![extra];
    let changed = store.update(&startup.stamp, saved).unwrap();

    let reloaded = reload(&mut client, session.id).await;
    let settings = reloaded
        .settings
        .expect("a daemon with inference reports them");
    assert_eq!(settings.hot, Some(changed.stamp.to_revision()));
    assert!(settings.restart_pending.is_empty(), "{settings:?}");
    assert_eq!(settings.error, None);
    assert!(
        reloaded
            .inventory
            .skills
            .iter()
            .any(|skill| skill.name == "reloaded-skill"),
        "{:?}",
        reloaded.inventory.skills
    );

    let run = turn(&mut client, &session, "after the reload").await;
    let (mut stream, body) = request(&listener).await;
    assert!(system(&body).contains("prompt-saved-before-reload"));
    assert!(system(&body).contains("\"name\":\"reloaded-skill\""));
    reply(&mut stream, &stop()).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    drop(client);
    daemon.stop().await;
}

/// A saved setting the daemon reads only at startup is named as waiting for
/// a restart. A reload applies nothing and writes no applied record.
#[tokio::test]
async fn a_reload_names_settings_that_wait_for_a_restart_and_applies_nothing() {
    use quip_runtime::{ExecutionSettings, ExternalQwenSettings};
    let fixture = Fixture::new();
    let startup = quip_runtime::Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings::default()),
        ..quip_runtime::Settings::default()
    };
    let (daemon, mut client, store, startup) =
        live_daemon(&fixture, "http://127.0.0.1:1/v1/chat/completions", startup).await;
    let session = empty_home_chat(&fixture, &mut client).await;
    let applied =
        |directory: &std::path::Path| fs::read(directory.join("applied-settings.json")).ok();
    let before = (
        applied(&fixture.paths.state),
        applied(&fixture.paths.config),
    );
    let mut saved = startup.settings.clone();
    let ExecutionSettings::ExternalQwen(external) = &mut saved.execution else {
        unreachable!("the daemon started from external settings");
    };
    external.context_tokens = 262_144;
    store.update(&startup.stamp, saved).unwrap();

    let reloaded = reload(&mut client, session.id).await;
    let settings = reloaded.settings.unwrap();
    assert_eq!(settings.restart_pending.len(), 1, "{settings:?}");
    assert!(
        settings.restart_pending[0].ends_with("context_tokens"),
        "{settings:?}"
    );
    assert_eq!(settings.error, None);
    assert_eq!(
        (
            applied(&fixture.paths.state),
            applied(&fixture.paths.config)
        ),
        before
    );
    drop(client);
    daemon.stop().await;
}

/// A settings file that cannot be read is reported with the inventory,
/// which the reload still returns.
#[tokio::test]
async fn a_reload_reports_an_unreadable_settings_file_and_still_returns_the_inventory() {
    let fixture = Fixture::new();
    let (daemon, mut client, _store, _startup) = live_daemon(
        &fixture,
        "http://127.0.0.1:1/v1/chat/completions",
        quip_runtime::Settings::default(),
    )
    .await;
    let session = empty_home_chat(&fixture, &mut client).await;
    write(
        &fixture.paths.config.join("settings.toml"),
        "schema_version = [",
    );

    let reloaded = reload(&mut client, session.id).await;
    assert!(reloaded.settings.unwrap().error.is_some());
    assert!(
        reloaded
            .inventory
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.starts_with("settings.toml error: ")),
        "{:?}",
        reloaded.inventory.diagnostics
    );
    drop(client);
    daemon.stop().await;
}
