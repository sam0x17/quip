//! Obligations: copies of what the user sends as an agent, cycle notices,
//! reminders, wait timeouts, reply capture and relays across levels.

use super::*;

/// Concurrent turns and inference, with mail turns unspaced, so each
/// session's turns arrive as soon as they start.
fn wide_config(endpoint: &str) -> ExecutionConfig {
    let mut config = s6_config(endpoint, (64, 4));
    config.mail_limits.spacing_ms = 0;
    config
}

/// Whether a provider request is a turn of the agent `id`.
fn turn_of(body: &Value, id: AgentId) -> bool {
    body["messages"].as_array().unwrap().iter().any(|message| {
        message["role"] == "system"
            && message["content"]
                .to_string()
                .contains(&format!("You are delegated agent {id}"))
    })
}

/// Accept one provider request for each session in `ids`, in any order, and
/// return them in the order of `ids`. A session that is not an agent is the
/// root.
async fn turns_of(listener: &TcpListener, ids: &[SessionId]) -> Vec<(TcpStream, Value)> {
    let mut found: Vec<Option<(TcpStream, Value)>> = ids.iter().map(|_| None).collect();
    for _ in ids {
        let (call, body) = request(listener).await;
        let index = ids
            .iter()
            .position(|id| turn_of(&body, *id))
            .or_else(|| (!from_child(&body)).then(|| ids.len() - 1))
            .expect("a turn of an expected session");
        assert!(found[index].is_none(), "two turns of one session");
        found[index] = Some((call, body));
    }
    found.into_iter().map(Option::unwrap).collect()
}

/// The text of every message in a provider request.
fn texts(body: &Value) -> String {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| {
            message["content"]
                .as_str()
                .map_or_else(|| message["content"].to_string(), str::to_owned)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A root, a middle agent the user spawned, and the grandchild the middle
/// agent spawned. The middle agent ends its turn awaiting the grandchild,
/// and the grandchild's first request is returned unanswered.
async fn three_levels(
    client: &mut Client,
    listener: &TcpListener,
    root: SessionId,
) -> (AgentRecord, AgentRecord, TcpStream) {
    let middle = spawn_research_child(client, root, "Delegate the fixture inspection.").await;
    let (mut call, body) = request(listener).await;
    assert!(turn_of(&body, middle.id));
    let spawn =
        json!({"objective": "Inspect the fixture.", "workspace": "research", "name": "Inspector"});
    reply(&mut call, &tool("spawn", "agent_spawn", spawn)).await;
    let grandchild = bounded(async {
        loop {
            if let Some(grandchild) = list(client, middle.id).await.pop() {
                break grandchild;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let mut turns = turns_of(listener, &[middle.id, grandchild.id])
        .await
        .into_iter();
    let (mut call, _) = turns.next().unwrap();
    say(&mut call, "Delegated the inspection.").await;
    let waiting = child_at(client, middle.id, AgentState::Waiting).await;
    assert_eq!(waiting.reason.as_deref(), Some("awaiting delegated work"));
    let (call, _) = turns.next().unwrap();
    (middle, grandchild, call)
}

/// The user answers a grandchild's question as the middle agent. The middle
/// agent starts no turn for its copy; it reads the copy at its next turn,
/// and its own answer is then refused as a second one.
#[tokio::test]
async fn user_answer_as_middle_agent_is_copied_to_it_quietly() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start_config(Some(wide_config(&endpoint))).await;
    let root = fixture.session(&mut client).await;
    let (middle, grandchild, mut call) = three_levels(&mut client, &listener, root.id).await;

    // The grandchild asks; the middle agent's turn for the question reads
    // it, and the user answers as the middle agent while that turn runs.
    ask_parent(&mut call, middle.id).await;
    let mut turns = turns_of(&listener, &[middle.id, grandchild.id])
        .await
        .into_iter();
    let (mut middle_call, body) = turns.next().unwrap();
    assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
    let question = inbox(&mut client, middle.id)
        .await
        .into_iter()
        .find(|item| item.item.mail.kind == MailKind::Question)
        .unwrap()
        .item
        .mail
        .id;
    let (mut call, _) = turns.next().unwrap();
    say(&mut call, "Waiting for the answer.").await;
    child_at(&mut client, grandchild.id, AgentState::Waiting).await;
    user_reply(
        &mut client,
        (middle.id, grandchild.id),
        (MailKind::Answer, Some(question)),
        ANSWER,
    )
    .await;
    say(&mut middle_call, "Thinking about it.").await;
    child_at(&mut client, middle.id, AgentState::Waiting).await;

    // Only the grandchild runs: the copy is quiet.
    let (mut call, body) = request(&listener).await;
    assert!(turn_of(&body, grandchild.id));
    assert_model_mail(&body, ANSWER, AgentMailOrigin::User);
    say(&mut call, RESULT).await;
    child_at(&mut client, grandchild.id, AgentState::Complete).await;

    // The middle agent reads the copy with the grandchild's completion, and
    // a second answer is refused with the first.
    let (mut call, body) = request(&listener).await;
    assert!(turn_of(&body, middle.id));
    let text = texts(&body);
    let answer = inbox(&mut client, grandchild.id)
        .await
        .into_iter()
        .find(|item| item.item.mail.kind == MailKind::Answer)
        .unwrap()
        .item
        .mail
        .id;
    assert!(
        text.contains(&format!(
            "answer {} from the user, acting as you, to Inspector (your child agent) (copy for your information)",
            &answer.to_string()[..8]
        )),
        "{text}"
    );
    assert!(text.contains(ANSWER), "{text}");
    let run = active_run(&mut client, middle.id).await;
    let late = json!({"kind": "answer", "reply_to": question, "body": "Report 41."});
    reply(&mut call, &tool("late", "agent_send", late)).await;
    let (mut call, _) = request(&listener).await;
    let refusal = known_refusal(&mut client, run.id).await;
    assert!(
        refusal.contains("was already answered by the user acting as you"),
        "{refusal}"
    );
    say(&mut call, RESULT).await;
    child_at(&mut client, middle.id, AgentState::Complete).await;
    daemon.stop().await;
}

/// A wait with a timeout ends when it passes: the waiter wakes for the wait
/// and reads why it ended, while the child it waited for keeps working.
#[tokio::test]
async fn wait_timeout_resolves_and_wakes() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start_config(Some(wide_config(&endpoint))).await;
    let root = fixture.session(&mut client).await;
    let root_run = start_turn(&mut client, &root).await;
    let (mut call, _) = request(&listener).await;
    let spawn =
        json!({"objective": "Inspect the fixture.", "workspace": "research", "name": "Inspector"});
    reply(&mut call, &tool("spawn", "agent_spawn", spawn)).await;
    let child = bounded(async {
        loop {
            if let Some(child) = list(&mut client, root.id).await.pop() {
                break child;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let mut turns = turns_of(&listener, &[child.id, root.id]).await.into_iter();
    // The child's first request stays open: it is still working.
    let (mut child_call, _) = turns.next().unwrap();
    let (mut call, _) = turns.next().unwrap();
    let wait = AgentWait::Child {
        agent_id: child.id,
        timeout_seconds: Some(1),
    };
    reply(
        &mut call,
        &tool("wait", "agent_wait", serde_json::to_value(wait).unwrap()),
    )
    .await;
    assert_eq!(
        finished_run(&mut client, root_run.id).await.state,
        RunState::Completed
    );

    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let text = texts(&body);
    assert!(
        text.contains("Your wait for Inspector timed out after 1 second; it has not finished."),
        "{text}"
    );
    let run = active_run(&mut client, root.id).await;
    assert_eq!(
        run_origin(&mut client, run.id).await.unwrap().trigger,
        AgentTurnTrigger::WaitResolved { wait }
    );
    let notice = newest_mail(&mut client, root.id).await;
    assert_eq!(
        notice.context.unwrap().event,
        Some(MailEvent::WaitTimedOut { wait })
    );
    say(&mut call, "Carrying on without the inspection.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );

    // The child still finishes, and the root hears about it once.
    say(&mut child_call, RESULT).await;
    child_at(&mut client, child.id, AgentState::Complete).await;
    let (call, body) = request(&listener).await;
    assert!(texts(&body).contains("completed its assignment"));
    let run = active_run(&mut client, root.id).await;
    acknowledge(&mut client, call, &run).await;
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
}
