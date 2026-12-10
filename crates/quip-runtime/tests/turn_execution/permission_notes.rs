//! A model is told what its agent permissions allow while settings restrict
//! them, and told at its next request when the user changes them, mid-turn,
//! between turns, during a goal and while it waits behind another chat. A
//! widening during a final answer continues the turn. A full-access chat is
//! told nothing.
use super::permissions_live::{
    RESEARCH_SECTION, advertised, begin, follow_up, permissions_section, queued_for_model, saved,
    say, set_permissions, start, system_patches,
};
use super::*;

/// The note of a widening from research settings to full access.
const WIDENED: &str = "[Quip] Agent permissions changed. Now allowed: file writes, shell commands.";

/// The note of that widening while the model wrote its final answer.
const CONTINUE: &str = "[Quip] Agent permissions changed while you were writing your last \
     message. Now allowed: file writes, shell commands. If you stopped because you lacked them, \
     continue now; otherwise reply only with \"OK\".";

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
/// user's message. The other chat, whose final answer was written during
/// the widening, continues its turn, in whichever order the slot goes.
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

    let mut waited = None;
    for _ in 0..2 {
        let (mut call, request) = request(&listener).await;
        assert!(advertised(&request, "write") && advertised(&request, "bash"));
        assert!(!system_prompt(&request).contains("Agent permissions"));
        let note = messages(&request).last().unwrap()["content"][0]["text"].clone();
        if roles(&request).len() == 3 {
            assert_eq!(messages(&request)[2]["content"], "Done.");
            assert_eq!(note, CONTINUE);
            say(&mut call, "OK").await;
        } else {
            waited = Some(request);
            say(&mut call, "Written.").await;
        }
    }
    let first = waited.expect("the waiting turn's request");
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

/// Creates a goal in `session` whose objective is `objective`.
async fn create_goal(client: &mut Client, session: &Session, objective: &str) {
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
        ask(client, ClientAction::GoalCommand(Box::new(create))).await
    else {
        panic!("expected goal receipt");
    };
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
    create_goal(&mut client, &session, objective).await;
    let (mut call, first) = request(&listener).await;
    assert!(first.to_string().contains(objective));
    assert!(system_prompt(&first).contains(RESEARCH_SECTION));
    set_permissions(&store, AgentPermissions::FULL);
    reply(&mut call, &tool("look", "ls", json!({}))).await;
    let (mut call, second) = request(&listener).await;
    assert!(advertised(&second, "write"));
    assert!(!system_prompt(&second).contains("Agent permissions"));
    let last = messages(&second).last().unwrap();
    assert_eq!(last["role"], "tool");
    let result = last["content"].as_str().unwrap();
    assert!(result.ends_with(&format!("\n{WIDENED}")), "{result}");
    reply(
        &mut call,
        &tool(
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

/// A widening while the model writes a final answer continues the turn: the
/// same run sends one more request, with the new tools and a note asking the
/// model to continue, and the model goes on to use them.
#[tokio::test]
async fn a_widening_during_a_final_answer_continues_the_turn_with_the_new_tools() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(!advertised(&first, "write"));
    set_permissions(&store, AgentPermissions::FULL);
    say(
        &mut call,
        "I can only read files, so I cannot write output.txt.",
    )
    .await;
    let (mut call, second) = request(&listener).await;
    assert!(advertised(&second, "write") && advertised(&second, "bash"));
    assert!(!system_prompt(&second).contains("Agent permissions"));
    assert_eq!(roles(&second), ["user", "assistant", "user"]);
    assert_eq!(
        messages(&second)[3]["content"],
        json!([{"type": "text", "text": CONTINUE}])
    );
    let write = json!({"path": "output.txt", "content": "Written.\n"});
    reply(&mut call, &tool("write-it", "write", write)).await;
    let (mut call, third) = request(&listener).await;
    assert_eq!(
        roles(&third),
        ["user", "assistant", "user", "assistant", "tool"]
    );
    say(&mut call, "Wrote output.txt.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("output.txt")).unwrap(),
        "Written.\n"
    );
    let nodes = history(&mut client, session.active_branch).await;
    assert_eq!(count(&nodes, is_note), 1);
    daemon.stop().await;
}

/// A goal attempt's report written during a widening ends the attempt as
/// the model wrote it; the goal's next attempt is told of the change.
#[tokio::test]
async fn a_goal_report_written_during_a_widening_ends_its_attempt() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    create_goal(
        &mut client,
        &session,
        "Write summary.txt with a one-line summary.",
    )
    .await;
    let (mut call, _) = request(&listener).await;
    set_permissions(&store, AgentPermissions::FULL);
    let report =
        "I could not write summary.txt.\n```quip-goal\n{\"revision\":1,\"criteria\":{}}\n```";
    say(&mut call, report).await;
    let (_call, next) = request(&listener).await;
    assert!(advertised(&next, "write"));
    let messages = messages(&next);
    let [.., answer, note] = messages else {
        panic!("expected the report and a note: {next}");
    };
    assert_eq!(answer["content"], report);
    assert_eq!(note["content"], json!([{"type": "text", "text": WIDENED}]));
    daemon.stop().await;
}
