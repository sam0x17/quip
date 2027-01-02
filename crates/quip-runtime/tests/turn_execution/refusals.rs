//! In the daemon, a call the agent permissions refuse names its cause
//! before it starts, in an ephemeral chat too, and a redirect, which can
//! restart a finished child, needs sub-agents like a follow-up does.
use super::permissions_live::{advertised, begin, saved, say, start};
use super::*;
use quip_runtime::SettingsStore;

const NO_SPAWN: AgentPermissions = AgentPermissions {
    spawn: false,
    ..AgentPermissions::FULL
};

const NO_SHELL: AgentPermissions = AgentPermissions {
    shell: false,
    ..AgentPermissions::FULL
};

/// The write `/settings` makes for an agents-only save.
fn set_permissions(store: &SettingsStore, permissions: AgentPermissions) {
    let snapshot = store.load().unwrap();
    let mut settings = snapshot.settings;
    settings.agents.permissions = permissions;
    store.update(&snapshot.stamp, settings).unwrap();
}

/// Begins the user's turn after the turns the chat has had.
async fn begin_after(client: &mut Client, session: &Session) -> Run {
    let ServerResult::Branch(branch) = ask(
        client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected the branch");
    };
    receipt_run(&command(
        ask(
            client,
            ClientAction::StartTurn(Box::new(prompt(session, branch.context_revision))),
        )
        .await,
    ))
}

async fn agent(client: &mut Client, agent_id: AgentId) -> AgentRecord {
    let ServerResult::Agent(record) = ask(client, ClientAction::GetAgent { agent_id }).await else {
        panic!("expected the child");
    };
    *record
}

async fn inbox(client: &mut Client, session_id: SessionId) -> Vec<AgentInboxItem> {
    let ServerResult::AgentInbox(items) = ask(
        client,
        ClientAction::ReadAgentInbox {
            session_id,
            after: 0,
            limit: 10,
            unread_only: false,
            newest_first: false,
            before: None,
        },
    )
    .await
    else {
        panic!("expected the child's mailbox");
    };
    items
}

/// The call settled before it started, refused because the settings turn
/// sub-agents off, with `text`.
fn assert_spawn_refused(tool: &ToolInvocation, text: &str) {
    assert_eq!(tool.state, ToolState::Settled, "{tool:?}");
    let outcome = tool.outcome.as_ref().unwrap();
    assert!(outcome.is_error && outcome.not_started(), "{outcome:?}");
    assert_eq!(outcome.content, [ContentBlock::text(text)]);
    assert_eq!(
        outcome.structured_content["permission_denied"],
        json!({"capability": "spawn", "source": "settings"})
    );
}

/// With sub-agents turned off, a follow-up written before the change and a
/// redirect to a finished child are refused, and the child stays complete;
/// an update reaches it.
#[tokio::test]
async fn sub_agents_off_refuse_a_redirect_and_a_follow_up_but_send_an_update() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let parent = fixture.session(&mut client).await;
    let spawn = AgentControlRequest {
        id: CommandId::new(),
        session_id: parent.id,
        command: AgentUserCommand::Spawn(Box::new(AgentSpawnArgs {
            inherit_memory: false,
            context: None,
            effort: None,
            reason: None,
            objective: "Check the fixture.".into(),
            model: None,
            name: None,
            permissions: None,
            workspace: Some(AgentWorkspaceChoice::Shared),
        })),
    };
    let ServerResult::AgentCommand(receipt) =
        ask(&mut client, ClientAction::AgentCommand(Box::new(spawn))).await
    else {
        panic!("expected a spawn receipt");
    };
    let AgentCommandResult::Agent(child) = receipt.result else {
        panic!("expected a child");
    };
    let (mut call, _) = request(&listener).await;
    say(&mut call, "Checked.").await;
    bounded(async {
        while agent(&mut client, child.id).await.state != AgentState::Complete {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    // The child's status mail wakes the chat, whose turn ends before the
    // user's begins.
    let (mut call, woken) = request(&listener).await;
    assert!(
        woken["messages"]
            .to_string()
            .contains("completed its assignment"),
        "{woken}"
    );
    let ServerResult::ActiveRun(Some(wake)) = ask(
        &mut client,
        ClientAction::GetActiveRun {
            session_id: parent.id,
        },
    )
    .await
    else {
        panic!("expected the turn the status mail started");
    };
    say(&mut call, "Noted.").await;
    assert_eq!(
        finished_run(&mut client, wake.id).await.state,
        RunState::Completed
    );

    let run = begin_after(&mut client, &parent).await;
    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, "agent_follow_up"));
    set_permissions(&store, NO_SPAWN);
    reply(
        &mut call,
        &tool(
            "follow-up",
            "agent_follow_up",
            json!({"agent_id": child.id, "objective": "Check it again."}),
        ),
    )
    .await;
    let (mut call, second) = request(&listener).await;
    assert!(!advertised(&second, "agent_follow_up") && !advertised(&second, "agent_spawn"));
    assert!(advertised(&second, "agent_send"));
    let mail = |kind, body| json!({"recipient": child.id, "kind": kind, "body": body});
    reply(
        &mut call,
        &silent_tool(
            "redirect",
            "agent_send",
            mail("redirect", "Check it again."),
        ),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    reply(
        &mut call,
        &silent_tool(
            "update",
            "agent_send",
            mail("update", "Thanks, that settles it."),
        ),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );

    let tools = invocations(&mut client, run.id).await;
    let [follow_up, redirect, update] = tools.as_slice() else {
        panic!("expected three calls: {tools:?}");
    };
    assert_spawn_refused(
        follow_up,
        "Starting sub-agents is turned off in Quip's agent permissions. The user can turn it on at \
         any time with /permissions or in /settings, under Agent permissions and coordination; \
         agent_follow_up then appears in your tool list.",
    );
    assert_spawn_refused(
        redirect,
        "Redirecting a child can restart it, and starting sub-agents is turned off in Quip's agent \
         permissions. Use kind update to message a running child, or ask the user to turn \
         sub-agents on with /permissions or in /settings, under Agent permissions and \
         coordination.",
    );
    assert_eq!(update.state, ToolState::Settled);
    assert!(!update.outcome.as_ref().unwrap().is_error, "{update:?}");
    assert_eq!(
        agent(&mut client, child.id).await.state,
        AgentState::Complete
    );
    let bodies: Vec<_> = inbox(&mut client, child.id)
        .await
        .into_iter()
        .map(|item| (item.item.mail.kind, item.item.mail.body))
        .collect();
    assert_eq!(
        bodies,
        [(MailKind::Update, "Thanks, that settles it.".to_owned())]
    );
    daemon.stop().await;
}

/// The user's spawn under settings that turn sub-agents off, and a research
/// child that would write, are refused with texts that say why.
#[tokio::test]
async fn user_spawn_refusals_say_why_nothing_started() {
    let fixture = Fixture::new();
    let (_listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_SPAWN);
    let (daemon, mut client) = start(&fixture, &store).await;
    let parent = fixture.session(&mut client).await;
    let spawn = |workspace, permissions| AgentControlRequest {
        id: CommandId::new(),
        session_id: parent.id,
        command: AgentUserCommand::Spawn(Box::new(AgentSpawnArgs {
            inherit_memory: false,
            context: None,
            effort: None,
            reason: None,
            objective: "Check the fixture.".into(),
            model: None,
            name: None,
            permissions,
            workspace: Some(workspace),
        })),
    };
    let refused = |result: Result<ServerResult, RuntimeError>| match result {
        Err(RuntimeError::Remote(error)) => error.message,
        other => panic!("expected a refusal: {other:?}"),
    };
    let off = client
        .request(ClientAction::AgentCommand(Box::new(spawn(
            AgentWorkspaceChoice::Shared,
            None,
        ))))
        .await;
    assert_eq!(
        refused(off),
        "Starting sub-agents is turned off in Quip's agent permissions. Turn it on with \
         /permissions or in /settings, under Agent permissions and coordination. Nothing was \
         started."
    );
    set_permissions(&store, AgentPermissions::FULL);
    let research = client
        .request(ClientAction::AgentCommand(Box::new(spawn(
            AgentWorkspaceChoice::Research,
            Some(AgentPermissions::FULL.into()),
        ))))
        .await;
    assert_eq!(
        refused(research),
        "A research workspace is read-only. Use a worktree or shared workspace for a child that \
         writes. Nothing was started."
    );
    let ServerResult::Agents(children) = ask(
        &mut client,
        ClientAction::ListAgents {
            parent_id: parent.id,
            after: None,
            limit: 10,
            visible_only: false,
            include_capacity: false,
        },
    )
    .await
    else {
        panic!("expected the children");
    };
    assert!(children.is_empty());
    daemon.stop().await;
}

/// What the model read for the only call in `request`, an error, without
/// the delimiters that enclose it as data.
fn tool_error(request: &Value) -> String {
    let results: Vec<_> = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    let [result] = results.as_slice() else {
        panic!("expected one call's result: {request}");
    };
    result["content"]
        .as_str()
        .map(super::without_delimiters)
        .and_then(|content| {
            content
                .strip_prefix("Tool reported an error:\n\n")
                .map(str::to_owned)
        })
        .expect("the model reads the call's error")
}

/// An ephemeral chat keeps a durable intent only for a call that starts.
/// A call refused before it starts has none, and the model still reads the
/// refusal and the turn goes on: a shell command under settings that turn
/// the shell off, and, under full permissions, a tool the chat does not
/// have.
#[tokio::test]
async fn an_ephemeral_chat_reads_a_refusal_made_before_the_call_started() {
    let cases = [
        (
            NO_SHELL,
            "bash",
            json!({"command": "touch ran"}),
            "Shell commands are turned off in Quip's agent permissions. The user can turn them on \
             at any time with /permissions or in /settings, under Agent permissions and \
             coordination; bash then appears in your tool list.",
        ),
        (
            AgentPermissions::FULL,
            "web_search",
            json!({"query": "quip"}),
            "Tool web_search is not available in this chat.",
        ),
    ];
    for (permissions, name, arguments, text) in cases {
        let fixture = Fixture::new();
        let (listener, endpoint) = listener().await;
        let store = saved(&fixture, endpoint, permissions);
        let (daemon, mut client) = start(&fixture, &store).await;
        let CommandResult::Session(session) =
            command(ask(&mut client, fixture.ephemeral_create()).await).result
        else {
            panic!("expected the ephemeral session");
        };
        let run = begin(&mut client, &session).await;
        let (mut call, _) = request(&listener).await;
        reply(&mut call, &tool("refused", name, arguments)).await;
        let (mut call, next) = request(&listener).await;
        assert_eq!(tool_error(&next), text, "{name}");
        say(&mut call, "Done.").await;
        assert_eq!(
            finished_run(&mut client, run.id).await.state,
            RunState::Completed,
            "{name}"
        );
        assert!(!fixture.cwd.join("ran").exists());
        drop(client);
        daemon.stop().await;
        let durable = quip_store::Store::open(fixture.paths.database()).unwrap();
        assert!(
            !durable.has_ephemeral_effects(run.id).unwrap(),
            "{name} recorded no intent"
        );
    }
}

/// A spawn the runtime refuses, here a research child asked to write, is
/// recorded like a refusal decided before the call started, with the
/// capability and the restriction that excluded it.
#[tokio::test]
async fn a_spawn_the_runtime_refuses_records_why() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let parent = fixture.session(&mut client).await;
    let run = begin(&mut client, &parent).await;
    let (mut call, _) = request(&listener).await;
    let spawn = json!({
        "objective": "Write the fixture.",
        "workspace": "research",
        "permissions": AgentPermissions::FULL,
    });
    reply(&mut call, &tool("spawn", "agent_spawn", spawn)).await;
    let (mut call, next) = request(&listener).await;
    let text = "A research workspace is read-only. Use a worktree or shared workspace for a \
                child that writes. Nothing was started.";
    assert_eq!(tool_error(&next), text);
    say(&mut call, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let tools = invocations(&mut client, run.id).await;
    let [spawn] = tools.as_slice() else {
        panic!("expected one call: {tools:?}");
    };
    let outcome = spawn.outcome.as_ref().unwrap();
    assert!(outcome.is_error && outcome.not_started(), "{outcome:?}");
    assert_eq!(
        outcome.structured_content["permission_denied"],
        json!({"capability": "file_write", "source": "workspace"})
    );
    daemon.stop().await;
}
