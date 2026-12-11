//! In the daemon, a chat's saved tool flags decide which tools its requests
//! offer and which calls start, for a durable chat and for a temporary one,
//! whose flags live in its memory journal. A change saved between turns
//! applies to the next one.
use super::permissions_live::{begin, say};
use super::*;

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
    for tool in ["read", "write", "grep", "find", "ls"] {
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
