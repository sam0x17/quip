//! A model is told what its agent permissions allow while settings restrict
//! them, and told at its next request when the user changes them, mid-turn,
//! between turns, during a goal and while it waits behind another chat. A
//! final answer written during a change ends its turn as written. A
//! full-access chat is told nothing.
use super::permissions_live::{
    NO_SHELL, RESEARCH_SECTION, advertised, begin, follow_up, permissions_section,
    queued_for_model, saved, say, set_permissions, start, system_patches,
};
use super::*;

/// The note of a widening from research settings to full access.
const WIDENED: &str = "[Quip] Agent permissions changed. Now allowed: file writes, shell commands.";

fn messages(request: &Value) -> &[Value] {
    request["messages"].as_array().unwrap()
}

fn system_prompt(request: &Value) -> &str {
    messages(request)[0]["content"].as_str().unwrap()
}

/// The roles of a request's messages after its system prompt.
fn roles(request: &Value) -> Vec<&str> {
    messages(request)[1..]
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect()
}

fn count(nodes: &[ConversationNode], kind: fn(&NodePayload) -> bool) -> usize {
    nodes.iter().filter(|node| kind(&node.payload)).count()
}

fn is_note(payload: &NodePayload) -> bool {
    matches!(payload, NodePayload::CustomMessage { kind, display: false, .. } if kind == "quip_permissions")
}

fn is_edit(payload: &NodePayload) -> bool {
    matches!(payload, NodePayload::ContextEdit { .. })
}

/// Settings saved again with full access, during a request and while a
/// tool's result waits, change nothing the model reads or the journal holds.
#[tokio::test]
async fn a_full_access_chat_is_told_nothing_when_its_settings_are_saved_mid_turn() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    set_permissions(&store, AgentPermissions::FULL);
    reply(&mut call, &tool("look", "ls", json!({}))).await;
    let (mut call, second) = request(&listener).await;
    set_permissions(&store, AgentPermissions::FULL);
    say(&mut call, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    for request in [&first, &second] {
        let text = request.to_string();
        assert!(!text.contains("Agent permissions"), "{text}");
    }
    assert_eq!(roles(&second), ["user", "assistant", "tool"]);
    let nodes = history(&mut client, session.active_branch).await;
    let patches = system_patches(&nodes);
    assert_eq!(patches.len(), 1, "only the chat's first patch");
    assert_eq!(permissions_section(patches[0]), None);
    assert_eq!(count(&nodes, is_note), 0);
    assert_eq!(count(&nodes, is_edit), 0);
    daemon.stop().await;
}

/// Under research settings the system prompt says what is off and why. A
/// widening while the model writes a tool call removes that section with
/// the tools it adds and is noted at the end of the tool result the next
/// request answers.
#[tokio::test]
async fn a_widening_mid_turn_is_noted_in_the_tool_result_the_next_request_answers() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(
        system_prompt(&first).ends_with(&format!("\n\n{RESEARCH_SECTION}")),
        "{first}"
    );
    set_permissions(&store, AgentPermissions::FULL);
    reply(&mut call, &tool("look", "ls", json!({}))).await;
    let (mut call, second) = request(&listener).await;
    assert!(advertised(&second, "bash"));
    assert!(!system_prompt(&second).contains("Agent permissions"));
    assert_eq!(roles(&second), ["user", "assistant", "tool"]);
    let result = messages(&second)[3]["content"].as_str().unwrap();
    assert!(result.ends_with(&format!("\n{WIDENED}")), "{result}");
    say(&mut call, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let nodes = history(&mut client, session.active_branch).await;
    let patches = system_patches(&nodes);
    assert_eq!(permissions_section(patches.last().unwrap()), Some(None));
    assert_eq!(count(&nodes, is_note), 0, "no message enters the turn");
    assert_eq!(count(&nodes, is_edit), 1);
    daemon.stop().await;
}

/// A widening made while a chat's next turn waits behind another chat for
/// the only inference slot is noted in that turn's first request, after the
/// user's message.
#[tokio::test]
async fn a_widening_while_the_next_turn_waits_behind_another_chat_is_noted_after_its_message() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let busy = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, "I can only read files.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );

    let busy_run = begin(&mut client, &busy).await;
    let (mut busy_call, _) = request(&listener).await;
    let run = follow_up(&mut client, &session).await;
    queued_for_model(&mut client, run.id).await;
    set_permissions(&store, AgentPermissions::FULL);
    say(&mut busy_call, "Done.").await;

    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, "write") && advertised(&first, "bash"));
    assert!(!system_prompt(&first).contains("Agent permissions"));
    assert_eq!(roles(&first), ["user", "assistant", "user", "user"]);
    let messages = messages(&first);
    assert_eq!(messages[2]["content"], "I can only read files.");
    assert_eq!(
        messages[3]["content"][0]["text"],
        "Write output.txt, read it, and report the result."
    );
    assert_eq!(
        messages[4]["content"],
        json!([{"type": "text", "text": WIDENED}])
    );
    say(&mut call, "Written.").await;
    for id in [run.id, busy_run.id] {
        assert_eq!(
            finished_run(&mut client, id).await.state,
            RunState::Completed
        );
    }
    let nodes = history(&mut client, session.active_branch).await;
    assert_eq!(count(&nodes, is_note), 1);
    daemon.stop().await;
}

/// A widening during a goal attempt's tool call is noted in the attempt's
/// next request.
#[tokio::test]
async fn a_widening_during_a_goal_attempt_is_noted_in_its_next_request() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let objective = "Write summary.txt with a one-line summary.";
    let create = GoalRequest {
        id: CommandId::new(),
        session_id: session.id,
        command: GoalUserCommand::Create {
            spec: GoalSpec {
                objective: objective.into(),
                criteria: vec!["summary.txt exists".into()],
            },
        },
    };
    let ServerResult::GoalCommand(_) =
        ask(&mut client, ClientAction::GoalCommand(Box::new(create))).await
    else {
        panic!("expected goal receipt");
    };
    let (mut call, first) = request(&listener).await;
    assert!(first.to_string().contains(objective));
    assert!(system_prompt(&first).contains(RESEARCH_SECTION));
    set_permissions(&store, AgentPermissions::FULL);
    reply(&mut call, &silent_tool("look", "ls", json!({}))).await;
    let (mut call, second) = request(&listener).await;
    assert!(advertised(&second, "write"));
    assert!(!system_prompt(&second).contains("Agent permissions"));
    let last = messages(&second).last().unwrap();
    assert_eq!(last["role"], "tool");
    let result = last["content"].as_str().unwrap();
    assert!(result.ends_with(&format!("\n{WIDENED}")), "{result}");
    reply(
        &mut call,
        &silent_tool(
            "goal-write",
            "write",
            json!({"path":"summary.txt","content":"One line.\n"}),
        ),
    )
    .await;
    let (mut call, third) = request(&listener).await;
    let last = messages(&third).last().unwrap();
    assert!(
        !last["content"].to_string().contains("[Quip]"),
        "one note per change: {last}"
    );
    say(&mut call, "Wrote summary.txt.").await;
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("summary.txt")).unwrap(),
        "One line.\n"
    );
    daemon.stop().await;
}

/// The agent record of `child` once it reaches `state`.
async fn child_at(client: &mut Client, child: AgentId, state: AgentState) -> AgentRecord {
    bounded(async {
        loop {
            let ServerResult::Agent(record) =
                ask(client, ClientAction::GetAgent { agent_id: child }).await
            else {
                panic!("expected the child");
            };
            if record.state == state {
                return *record;
            }
            assert!(!record.state.is_terminal(), "{record:?}");
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

/// A child's final answer written while the settings widen is its result:
/// its turn ends there, with no further request and no note, so its parent
/// gets the findings.
#[tokio::test]
async fn a_childs_final_answer_written_during_a_widening_is_its_result() {
    const FINDINGS: &str = "FINDINGS: the fixture has three files and all checks pass.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_SHELL);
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
    let (mut call, first) = request(&listener).await;
    assert!(!advertised(&first, "bash"));
    set_permissions(&store, AgentPermissions::FULL);
    say(&mut call, FINDINGS).await;

    let completed = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(completed.result.unwrap().summary, FINDINGS);
    let nodes = history(&mut client, child.branch_id).await;
    let answers: Vec<_> = nodes
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::Message(message) if message.role == Role::Assistant => {
                Some(message.content.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(answers, [vec![ContentBlock::text(FINDINGS)]]);
    assert_eq!(count(&nodes, is_note), 0);
    assert_eq!(count(&nodes, is_edit), 0);
    daemon.stop().await;
}

/// With research as the default workspace, a chat that may write files is
/// told that a research workspace keeps file writes and shell commands from
/// its sub-agents, and one it starts without arguments indeed gets neither.
#[tokio::test]
async fn a_chat_is_told_that_a_research_workspace_keeps_writes_from_its_sub_agents() {
    const OBJECTIVE: &str = "Inspect the fixture.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_SHELL);
    let snapshot = store.load().unwrap();
    let mut settings = snapshot.settings;
    settings.agents.default_workspace = AgentWorkspaceChoice::Research;
    store.update(&snapshot.stamp, settings).unwrap();
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, "write") && advertised(&first, "agent_spawn"));
    assert!(
        system_prompt(&first).ends_with(
            " Sub-agents you start without a permissions argument get your permissions and \
             follow the same settings, except that in a research workspace, which may be the \
             configured default, they get no file writes or shell commands."
        ),
        "{first}"
    );
    let spawn = json!({"objective": OBJECTIVE});
    reply(&mut call, &tool("spawn", "agent_spawn", spawn)).await;

    // The chat's next request and the child's first, in either order.
    for _ in 0..2 {
        let (mut call, request) = request(&listener).await;
        if request.to_string().contains("Write output.txt") {
            say(&mut call, "Started.").await;
        } else {
            assert!(request.to_string().contains(OBJECTIVE));
            assert!(advertised(&request, "read"));
            assert!(!advertised(&request, "write") && !advertised(&request, "bash"));
            say(&mut call, "Inspected.").await;
        }
    }
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let ServerResult::Agents(children) = ask(
        &mut client,
        ClientAction::ListAgents {
            parent_id: session.id,
            after: None,
            limit: 10,
            visible_only: false,
            include_capacity: false,
        },
    )
    .await
    else {
        panic!("expected the chat's children");
    };
    let [child] = children.as_slice() else {
        panic!("expected one child: {children:?}");
    };
    assert_eq!(child.workspace, AgentWorkspace::Research);
    assert_eq!(child.permissions, AgentPermissions::RESEARCH);
    daemon.stop().await;
}
