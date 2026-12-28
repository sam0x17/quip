//! In the daemon, a chat's saved tool flags decide which tools its requests
//! offer and which calls start, for a durable chat and for a temporary one,
//! whose flags live in its memory journal. A change saved between turns
//! applies to the next one. The `[tools]` settings narrow every chat at the
//! next check, mid-turn and without a restart, a file this build cannot read
//! whole never widens them, and a `[tools]` table that cannot be read holds
//! the turn until it is fixed.
use super::permissions_live::{advertised, begin, follow_up, saved, say, start, system_patches};
use super::*;
use quip_runtime::SettingsStore;

fn flags(tools: Option<&[&str]>, exclude: &[&str]) -> ToolFlags {
    let strings = |entries: &[&str]| entries.iter().map(|entry| (*entry).to_owned()).collect();
    ToolFlags {
        tools: tools.map(strings),
        exclude: strings(exclude),
        ..ToolFlags::default()
    }
}

fn offered(request: &Value) -> Vec<String> {
    let mut names: Vec<String> = request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
        .collect();
    names.sort();
    names
}

async fn durable_chat(fixture: &Fixture, client: &mut Client, tools: ToolFlags) -> Session {
    let environment = EnvironmentStore::open(&fixture.paths.state)
        .unwrap()
        .save(vec![
            (OsString::from("SHELL"), OsString::from("/bin/sh")),
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
        ])
        .unwrap();
    let response = ask(
        client,
        ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: fixture.cwd.to_str().unwrap().into(),
            name: "tool selection fixture".into(),
            environment: Some(environment),
            tools: Some(tools),
        }))),
    )
    .await;
    let CommandResult::Session(session) = command(response).result else {
        panic!("expected session");
    };
    session
}

#[tokio::test]
async fn a_durable_chat_offers_and_runs_only_its_saved_selection() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = durable_chat(&fixture, &mut client, flags(Some(&["read"]), &[])).await;
    let run = begin(&mut client, &session).await;
    let (mut stream, first) = request(&listener).await;
    let tools = offered(&first);
    assert!(tools.contains(&"read".to_owned()), "{tools:?}");
    assert!(
        tools
            .iter()
            .all(|tool| tool == "read" || tool == "load_skill"),
        "only read, and load_skill when skills are found: {tools:?}"
    );
    // A model may call what it was not offered: the call never starts.
    reply(
        &mut stream,
        &tool(
            "write-1",
            "write",
            json!({"path": "output.txt", "content": "never written"}),
        ),
    )
    .await;
    let (mut stream, second) = request(&listener).await;
    let refusal = "write is not in this chat's tool selection (--tools).";
    assert!(second["messages"].to_string().contains(refusal), "{second}");
    say(&mut stream, "Noted.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let [call] = <[ToolInvocation; 1]>::try_from(invocations(&mut client, run.id).await).unwrap();
    assert_eq!(call.state, ToolState::Settled);
    let outcome = call.outcome.unwrap();
    assert!(outcome.not_started());
    assert_eq!(
        outcome.structured_content,
        json!({"tool_selection_denied": {"tool": "write", "source": "chat"}, "not_started": true})
    );
    assert!(!fixture.cwd.join("output.txt").exists());

    // Cleared between turns, the selection gives every tool back.
    command(
        ask(
            &mut client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::SetChatTools {
                session_id: session.id,
                expected_revision: 0,
                flags: ToolFlags::default(),
            }))),
        )
        .await,
    );
    let ServerResult::Branch(branch) = ask(
        &mut client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected the branch");
    };
    let run = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, branch.context_revision))),
        )
        .await,
    ));
    let (mut stream, third) = request(&listener).await;
    let tools = offered(&third);
    for tool in BUILTIN_TOOL_NAMES.iter().chain(["agent_spawn"].iter()) {
        assert!(tools.contains(&(*tool).to_owned()), "{tool}: {tools:?}");
    }
    say(&mut stream, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn a_temporary_chat_reads_its_selection_from_its_memory_journal() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let ClientAction::OpenEphemeral {
        mut request,
        environment,
    } = fixture.ephemeral_create()
    else {
        panic!("expected an ephemeral create");
    };
    if let Command::CreateSession { tools, .. } = &mut request.command {
        *tools = Some(flags(None, &["bash", "e*"]));
    }
    let created = command(
        ask(
            &mut client,
            ClientAction::OpenEphemeral {
                request,
                environment,
            },
        )
        .await,
    );
    let CommandResult::Session(session) = created.result else {
        panic!("expected session");
    };
    let run = begin(&mut client, &session).await;
    let (mut stream, first) = super::request(&listener).await;
    let tools = offered(&first);
    for tool in ["read", "write", "grep", "find", "ls", "read_history"] {
        assert!(tools.contains(&tool.to_owned()), "{tool}: {tools:?}");
    }
    assert!(
        !tools.iter().any(|tool| tool == "bash" || tool == "edit"),
        "{tools:?}"
    );
    say(&mut stream, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    drop(client);
    daemon.stop().await;
}

/// What `quip settings set tools.exclude VALUE` writes.
fn set_exclude(store: &SettingsStore, value: Option<&str>) {
    let stamp = store.load().unwrap().stamp;
    store.set(&stamp, "tools.exclude", value).unwrap();
}

#[tokio::test]
async fn a_tools_exclusion_saved_mid_turn_reaches_the_next_call_and_request() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut stream, first) = request(&listener).await;
    assert!(advertised(&first, "bash"), "{first}");
    assert!(advertised(&first, "background_jobs"), "{first}");

    // Saved while the model answers with a call to the tool it was offered.
    set_exclude(&store, Some(r#"["bash"]"#));
    reply(
        &mut stream,
        &tool("bash-1", "bash", json!({"command": "echo never"})),
    )
    .await;
    let (mut stream, second) = request(&listener).await;
    assert!(!advertised(&second, "bash"), "{second}");
    assert!(!advertised(&second, "background_jobs"), "{second}");
    for name in ["read", "write", "edit", "agent_spawn"] {
        assert!(advertised(&second, name), "{name}: {second}");
    }
    let refusal = "bash is turned off by tools.exclude in Quip settings.";
    assert!(second["messages"].to_string().contains(refusal), "{second}");
    say(&mut stream, "Noted.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let [call] = <[ToolInvocation; 1]>::try_from(invocations(&mut client, run.id).await).unwrap();
    assert_eq!(call.state, ToolState::Settled);
    assert_eq!(
        call.outcome.unwrap().structured_content,
        json!({"tool_selection_denied": {"tool": "bash", "source": "settings"}, "not_started": true})
    );
    let nodes = history(&mut client, session.active_branch).await;
    let removed: Vec<_> = system_patches(&nodes)
        .iter()
        .flat_map(|patch| patch.tools_removed.clone())
        .collect();
    assert_eq!(removed, ["bash", "background_jobs"]);

    // Removing the key gives both tools back to the next turn.
    set_exclude(&store, None);
    let ServerResult::Branch(branch) = ask(
        &mut client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected the branch");
    };
    let run = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, branch.context_revision))),
        )
        .await,
    ));
    let (mut stream, third) = request(&listener).await;
    assert!(advertised(&third, "bash"), "{third}");
    assert!(advertised(&third, "background_jobs"), "{third}");
    say(&mut stream, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    drop(client);
    daemon.stop().await;
}

/// Replaces `settings.toml` the way an editor that saves atomically does.
fn rewrite(fixture: &Fixture, text: &str) {
    let temporary = fixture.paths.config.join("settings.toml.edit");
    fs::write(&temporary, text).unwrap();
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600)).unwrap();
    fs::rename(&temporary, fixture.paths.config.join("settings.toml")).unwrap();
}

/// A `[tools]` table this build cannot read neither narrows nor widens:
/// the call waits, without a request or a refusal, and runs soon after the
/// fix, under the fixed table, without a restart.
#[tokio::test]
async fn an_invalid_tools_table_holds_the_turn_until_it_is_fixed() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut stream, first) = request(&listener).await;
    assert!(advertised(&first, "bash"), "{first}");
    let good = fs::read_to_string(fixture.paths.config.join("settings.toml")).unwrap();
    rewrite(
        &fixture,
        &format!("{good}\n[tools]\ndefault = [\"agent_spawn\"]\n"),
    );
    reply(
        &mut stream,
        &tool(
            "write-1",
            "write",
            json!({"path": "held.txt", "content": "written after the fix\n"}),
        ),
    )
    .await;
    let preview = bounded(async {
        loop {
            if let ServerResult::TurnPreview(Some(preview)) = ask(
                &mut client,
                ClientAction::GetTurnPreview {
                    run_id: run.id,
                    after: None,
                },
            )
            .await
                && preview.phase == TurnPhase::WaitingForSettings
            {
                break preview;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert_eq!(
        preview.settings_keys.as_deref(),
        Some("tools.default is invalid")
    );
    assert!(
        timeout(Duration::from_millis(700), listener.accept())
            .await
            .is_err(),
        "no request while held"
    );
    assert!(!fixture.cwd.join("held.txt").exists());
    assert!(
        invocations(&mut client, run.id).await.is_empty(),
        "nothing refused or started"
    );

    rewrite(
        &fixture,
        &format!("{good}\n[tools]\nexclude = [\"bash\"]\n"),
    );
    // The hold reads the file again every 250 ms. Without that read the turn
    // would wait for a restart, and the request's own bound would fail.
    let (mut stream, second) = request(&listener).await;
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("held.txt")).unwrap(),
        "written after the fix\n"
    );
    assert!(!advertised(&second, "bash"), "{second}");
    assert!(advertised(&second, "write"), "{second}");
    say(&mut stream, "Saved.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    drop(client);
    daemon.stop().await;
}

/// The review's case: a hand edit that renames `[tools]` to `[tool]` leaves
/// a file this build cannot read whole, whose rest reads as no exclusion.
/// The exclusion stays in force: the turn's next request still leaves `bash`
/// out, and a call to it is refused without starting. Once the file reads
/// whole again, without the exclusion, the next turn offers `bash`.
#[tokio::test]
async fn a_renamed_tools_table_keeps_its_exclusion_until_the_file_reads_whole() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    set_exclude(&store, Some(r#"["bash"]"#));
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut stream, first) = request(&listener).await;
    assert!(!advertised(&first, "bash"), "{first}");

    let excluded = fs::read_to_string(fixture.paths.config.join("settings.toml")).unwrap();
    let renamed = excluded.replace("[tools]\n", "[tool]\n");
    assert_ne!(renamed, excluded);
    rewrite(&fixture, &renamed);
    assert!(
        store.load().is_err(),
        "this build cannot read the file whole"
    );
    reply(
        &mut stream,
        &tool("bash-1", "bash", json!({"command": "echo never"})),
    )
    .await;
    let (mut stream, second) = request(&listener).await;
    assert!(!advertised(&second, "bash"), "{second}");
    assert!(advertised(&second, "write"), "{second}");
    let refusal = "bash is turned off by tools.exclude in Quip settings.";
    assert!(second["messages"].to_string().contains(refusal), "{second}");
    say(&mut stream, "Noted.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let [call] = <[ToolInvocation; 1]>::try_from(invocations(&mut client, run.id).await).unwrap();
    assert_eq!(
        call.outcome.unwrap().structured_content,
        json!({"tool_selection_denied": {"tool": "bash", "source": "settings"}, "not_started": true})
    );

    let fixed = renamed.replace("[tool]\nexclude = [\"bash\"]\n", "");
    assert_ne!(fixed, renamed);
    rewrite(&fixture, &fixed);
    assert!(store.load().is_ok(), "the file reads whole again");
    let run = follow_up(&mut client, &session).await;
    let (mut stream, third) = request(&listener).await;
    assert!(advertised(&third, "bash"), "{third}");
    say(&mut stream, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    drop(client);
    daemon.stop().await;
}
