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
    reply(&mut call, &silent_tool("spawn", "agent_spawn", spawn)).await;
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
            &answer.to_string()[28..]
        )),
        "{text}"
    );
    assert!(text.contains(ANSWER), "{text}");
    let run = active_run(&mut client, middle.id).await;
    let late = json!({"kind": "answer", "reply_to": question, "body": "Report 41."});
    reply(&mut call, &silent_tool("late", "agent_send", late)).await;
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
        &silent_tool("wait", "agent_wait", serde_json::to_value(wait).unwrap()),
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

/// Whether any message in the session's mailbox is a cycle notice.
async fn has_cycle_notice(client: &mut Client, session: SessionId) -> bool {
    inbox(client, session).await.iter().any(|item| {
        matches!(
            item.context
                .as_ref()
                .and_then(|context| context.event.as_ref()),
            Some(MailEvent::Cycle { .. })
        )
    })
}

/// A middle agent that reads its child's question and keeps waiting for
/// that child gets two cycle notices, each a turn of its own. When it still
/// does not answer, its parent is told and woken.
#[tokio::test]
async fn settlement_cycle_notifies_the_owner_then_escalates() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start_config(Some(wide_config(&endpoint))).await;
    let root = fixture.session(&mut client).await;
    let (middle, grandchild, mut call) = three_levels(&mut client, &listener, root.id).await;
    ask_parent(&mut call, middle.id).await;
    let mut turns = turns_of(&listener, &[middle.id, grandchild.id])
        .await
        .into_iter();
    let (mut middle_call, body) = turns.next().unwrap();
    assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
    let (mut call, _) = turns.next().unwrap();
    say(&mut call, "Waiting for the answer.").await;
    child_at(&mut client, grandchild.id, AgentState::Waiting).await;
    say(&mut middle_call, "Not now.").await;

    for (notice, expected) in [(1, "is still unanswered"), (2, "Second notice")] {
        let (mut call, body) = request(&listener).await;
        assert!(turn_of(&body, middle.id), "notice {notice}");
        let text = texts(&body);
        assert!(text.contains(expected), "{text}");
        assert!(text.contains("Expects an answer") || notice == 2, "{text}");
        say(&mut call, "Still not now.").await;
    }

    // The root is told, from the middle agent, and woken.
    let (call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let text = texts(&body);
    assert!(
        text.contains(&format!(
            "{} has not answered question",
            child_name(&mut client, middle.id).await
        )) && text.contains("after two notices"),
        "{text}"
    );
    let told = newest_mail(&mut client, root.id).await;
    assert_eq!(told.item.mail.from, middle.id);
    assert!(matches!(
        told.context.unwrap().event,
        Some(MailEvent::Cycle { notice: 3, .. })
    ));
    let run = active_run(&mut client, root.id).await;
    acknowledge(&mut client, call, &run).await;
    // Nothing else runs: there is no fourth notice.
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
}

/// A grandchild's question goes up one level per turn and its answer comes
/// back the same way. The middle agent that passed it on gets no cycle
/// notice, and its answer names no question: it binds to the one it owes.
#[tokio::test]
async fn grandchild_question_relays_one_boundary_per_hop() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start_config(Some(wide_config(&endpoint))).await;
    let root = fixture.session(&mut client).await;
    let (middle, grandchild, mut call) = three_levels(&mut client, &listener, root.id).await;
    ask_parent(&mut call, middle.id).await;
    let mut turns = turns_of(&listener, &[middle.id, grandchild.id])
        .await
        .into_iter();
    // Hop 1: the middle agent reads the question and asks the root.
    let (mut middle_call, body) = turns.next().unwrap();
    assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
    let (mut call, _) = turns.next().unwrap();
    say(&mut call, "Waiting for the answer.").await;
    let relay = json!({"recipient": root.id, "kind": "question", "body": "Inspector asks which fixture value to report."});
    reply(&mut middle_call, &silent_tool("relay", "agent_send", relay)).await;
    let (mut call, body) = request(&listener).await;
    assert!(turn_of(&body, middle.id));
    say(&mut call, "Asked the root.").await;
    child_at(&mut client, middle.id, AgentState::Waiting).await;

    // Hop 2: the root reads it and answers.
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert!(texts(&body).contains("Inspector asks which fixture value to report."));
    let relayed = inbox(&mut client, root.id)
        .await
        .into_iter()
        .find(|item| item.item.mail.kind == MailKind::Question)
        .unwrap()
        .item
        .mail
        .id;
    let answer = json!({"kind": "answer", "reply_to": relayed, "body": ANSWER});
    reply(&mut call, &silent_tool("answer", "agent_send", answer)).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    say(&mut call, "Answered.").await;

    // Hop 3: the middle agent reads the answer and passes it down.
    let (mut call, body) = request(&listener).await;
    assert!(turn_of(&body, middle.id));
    assert_model_mail(&body, ANSWER, AgentMailOrigin::Agent);
    let down = json!({"kind": "answer", "body": ANSWER});
    reply(&mut call, &silent_tool("down", "agent_send", down)).await;
    let (mut call, body) = request(&listener).await;
    assert!(turn_of(&body, middle.id));
    say(&mut call, "Passed it on.").await;

    // Hop 4: the grandchild reads it and reports.
    let (mut call, body) = request(&listener).await;
    assert!(turn_of(&body, grandchild.id));
    assert_model_mail(&body, ANSWER, AgentMailOrigin::Agent);
    let answered = inbox(&mut client, grandchild.id)
        .await
        .into_iter()
        .find(|item| item.item.mail.kind == MailKind::Answer)
        .unwrap();
    let question = inbox(&mut client, middle.id)
        .await
        .into_iter()
        .find(|item| item.item.mail.kind == MailKind::Question)
        .unwrap()
        .item
        .mail
        .id;
    assert_eq!(answered.item.mail.reply_to, Some(question));
    say(&mut call, RESULT).await;
    child_at(&mut client, grandchild.id, AgentState::Complete).await;
    let (mut call, body) = request(&listener).await;
    assert!(turn_of(&body, middle.id));
    say(&mut call, RESULT).await;
    child_at(&mut client, middle.id, AgentState::Complete).await;
    let (call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let run = active_run(&mut client, root.id).await;
    acknowledge(&mut client, call, &run).await;
    root_is_idle(&mut client, &listener, root.id).await;
    for session in [root.id, middle.id, grandchild.id] {
        assert!(!has_cycle_notice(&mut client, session).await);
    }
    daemon.stop().await;
}

/// The reminders in a session's mailbox, oldest first.
async fn reminders(client: &mut Client, session: SessionId) -> Vec<AgentInboxItem> {
    inbox(client, session)
        .await
        .into_iter()
        .filter(|item| {
            matches!(
                item.context
                    .as_ref()
                    .and_then(|context| context.event.as_ref()),
                Some(MailEvent::Reminder { .. })
            )
        })
        .collect()
}

/// A middle agent that reads its parent's question and goes back to waiting
/// for its own child is reminded twice, each reminder a turn of its own,
/// and then left alone.
#[tokio::test]
async fn reminders_fire_twice_then_stop() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let mut config = wide_config(&endpoint);
    config.mail_limits.reminder_ms = 300;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let root = fixture.session(&mut client).await;
    let (middle, grandchild, mut grandchild_call) =
        three_levels(&mut client, &listener, root.id).await;

    // The root asks the middle agent and waits for the answer.
    let root_run = start_turn(&mut client, &root).await;
    let (mut call, _) = request(&listener).await;
    let ask = json!({"recipient": middle.id, "kind": "question", "body": QUESTION});
    reply(&mut call, &tool("ask", "agent_send", ask)).await;
    let mut turns = turns_of(&listener, &[middle.id, root.id]).await.into_iter();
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
    wait_for_answer(&mut call, question).await;
    assert_eq!(
        finished_run(&mut client, root_run.id).await.state,
        RunState::Completed
    );
    // The middle agent does not answer: it waits for its own child.
    wait_for_child(&mut middle_call, grandchild.id, "wait-inspector").await;
    child_at(&mut client, middle.id, AgentState::Waiting).await;

    for notice in 1..=2u8 {
        let (mut call, body) = request(&listener).await;
        assert!(turn_of(&body, middle.id), "reminder {notice}");
        let text = texts(&body);
        assert!(
            text.contains("Reminder:") && text.contains("has waited"),
            "{text}"
        );
        assert!(text.contains(&question.to_string()), "{text}");
        let run = active_run(&mut client, middle.id).await;
        let reminder = newest_mail(&mut client, middle.id).await;
        assert!(matches!(
            reminder.context.unwrap().event,
            Some(MailEvent::Reminder { notice: n, .. }) if n == notice
        ));
        say(&mut call, "Still waiting for Inspector.").await;
        assert_eq!(
            finished_run(&mut client, run.id).await.state,
            RunState::Completed
        );
    }
    // A third would be due by now; there is none.
    assert!(
        timeout(Duration::from_millis(700), listener.accept())
            .await
            .is_err()
    );
    assert_eq!(reminders(&mut client, middle.id).await.len(), 2);
    child_at(&mut client, middle.id, AgentState::Waiting).await;

    // The grandchild finishes and the middle agent answers at last.
    say(&mut grandchild_call, RESULT).await;
    child_at(&mut client, grandchild.id, AgentState::Complete).await;
    let (mut call, body) = request(&listener).await;
    assert!(turn_of(&body, middle.id));
    let answer = json!({"kind": "answer", "body": ANSWER});
    reply(&mut call, &silent_tool("answer", "agent_send", answer)).await;
    let mut turns = turns_of(&listener, &[middle.id, root.id]).await.into_iter();
    let (mut call, _) = turns.next().unwrap();
    say(&mut call, RESULT).await;
    let (mut call, body) = turns.next().unwrap();
    assert_model_mail(&body, ANSWER, AgentMailOrigin::Agent);
    say(&mut call, "Noted.").await;
    child_at(&mut client, middle.id, AgentState::Complete).await;
    let (call, _) = request(&listener).await;
    let run = active_run(&mut client, root.id).await;
    acknowledge(&mut client, call, &run).await;
    root_is_idle(&mut client, &listener, root.id).await;
    assert_eq!(reminders(&mut client, middle.id).await.len(), 2);
    daemon.stop().await;
}

/// A root chat that read a child's question and ended its turn without an
/// answer is not woken to answer it: the reminders are shown to the user as
/// quiet notes in the chat, and the user answers as the chat.
#[tokio::test]
async fn root_owner_reminder_goes_to_the_user_surface() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let mut config = wide_config(&endpoint);
    config.mail_limits.reminder_ms = 200;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Ask for the fixture value.").await;
    let (mut call, _) = request(&listener).await;
    ask_parent(&mut call, root.id).await;
    let mut turns = turns_of(&listener, &[child.id, root.id]).await.into_iter();
    let (mut call, _) = turns.next().unwrap();
    say(&mut call, "Waiting for the answer.").await;
    child_at(&mut client, child.id, AgentState::Waiting).await;
    let (mut call, body) = turns.next().unwrap();
    assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
    let run = active_run(&mut client, root.id).await;
    say(
        &mut call,
        "Inspector asks which value to report. Which one?",
    )
    .await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let question = inbox(&mut client, root.id)
        .await
        .into_iter()
        .find(|item| item.item.mail.kind == MailKind::Question)
        .unwrap()
        .item
        .mail
        .id;

    // Both reminders reach the chat without starting a turn.
    let both = bounded(async {
        loop {
            let found = reminders(&mut client, root.id).await;
            if found.len() == 2 {
                break found;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    for (number, reminder) in (1..).zip(&both) {
        let context = reminder.context.as_ref().unwrap();
        assert!(context.quiet, "{reminder:?}");
        assert_eq!(
            context.event,
            Some(MailEvent::Reminder {
                question,
                asked_at: match context.event {
                    Some(MailEvent::Reminder { asked_at, .. }) => asked_at,
                    _ => unreachable!(),
                },
                notice: number,
            })
        );
        assert_eq!(
            (reminder.item.mail.from, reminder.item.mail.to),
            (child.id, root.id)
        );
        assert!(
            reminder.item.mail.body.ends_with(&format!(
                "'{QUESTION}'. Answer it as this chat with kind answer."
            )),
            "{reminder:?}"
        );
    }
    root_is_idle(&mut client, &listener, root.id).await;
    assert!(
        timeout(Duration::from_millis(400), listener.accept())
            .await
            .is_err()
    );
    assert_eq!(reminders(&mut client, root.id).await.len(), 2);

    // The user answers as the chat; the child reads it and finishes.
    user_reply(
        &mut client,
        (root.id, child.id),
        (MailKind::Answer, Some(question)),
        ANSWER,
    )
    .await;
    let (mut call, body) = request(&listener).await;
    assert!(turn_of(&body, child.id));
    assert_model_mail(&body, ANSWER, AgentMailOrigin::User);
    say(&mut call, RESULT).await;
    child_at(&mut client, child.id, AgentState::Complete).await;
    let (call, body) = request(&listener).await;
    assert!(!from_child(&body));
    // The root's next turn reads the reminders with the child's completion.
    let text = texts(&body);
    assert!(text.contains("Answer it as this chat"), "{text}");
    let run = active_run(&mut client, root.id).await;
    acknowledge(&mut client, call, &run).await;
    root_is_idle(&mut client, &listener, root.id).await;
    daemon.stop().await;
}

/// A finished child that answers its parent's question in prose, in the
/// answer run the question started, has its final message sent as the
/// answer the parent waits for. Its result stays as recorded.
#[tokio::test]
async fn reply_capture_answers_with_the_final_text() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start_config(Some(wide_config(&endpoint))).await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, RESULT).await;
    let (call, _) = request(&listener).await;
    let run = active_run(&mut client, root.id).await;
    acknowledge(&mut client, call, &run).await;
    let finished = child_at(&mut client, child.id, AgentState::Complete).await;

    // Reopen a child with the pre-upgrade wait catalog. Its first
    // answer must still be the final node for implicit reply capture.
    let ServerResult::Branch(branch) = ask(
        &mut client,
        ClientAction::GetBranch {
            branch_id: child.branch_id,
        },
    )
    .await
    else {
        panic!("expected child branch")
    };
    command(
        ask(
            &mut client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::AppendNode {
                session_id: child.id,
                branch_id: child.branch_id,
                expected_revision: branch.context_revision,
                id: NodeId::new(),
                payload: NodePayload::SystemPatch(SystemPatch {
                    tools_added: vec![ToolDefinition {
                        name: "agent_wait".into(),
                        description:
                            "Yield your slot. Use kind=timer with timeout_seconds to wait.".into(),
                        parameters: json!({"type":"object"}),
                    }],
                    ..Default::default()
                }),
                lease: None,
                consume_mail: None,
            }))),
        )
        .await,
    );

    // Ordinary questions cannot wake a completed child. The refusal
    // reaches the parent so it can explicitly request one reply.
    let root_run = start_turn(&mut client, &root).await;
    let (mut call, _) = request(&listener).await;
    let plain = json!({"recipient":child.id, "kind":"question","body":QUESTION});
    reply(&mut call, &tool("ordinary", "agent_send", plain)).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert!(super::super::child_permissions::last_result(&body).contains("agent_follow_up"));
    assert!(client_idle(&mut client, child.id).await);
    assert!(
        inbox(&mut client, child.id)
            .await
            .iter()
            .all(|m| m.item.mail.kind != MailKind::Question)
    );
    let ask = json!({"agent_id": child.id, "question": QUESTION});
    reply(&mut call, &silent_tool("ask", "agent_follow_up", ask)).await;
    let mut turns = turns_of(&listener, &[child.id, root.id]).await.into_iter();
    let (mut child_call, body) = turns.next().unwrap();
    assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
    assert_eq!(body["messages"][0]["role"], "system");
    assert!(
        body["messages"][0]
            .to_string()
            .contains(COORDINATION_UPDATE)
    );
    let question = inbox(&mut client, child.id)
        .await
        .into_iter()
        .find(|item| item.item.mail.kind == MailKind::Question)
        .unwrap()
        .item
        .mail
        .id;
    let (mut call, _) = turns.next().unwrap();
    wait_for_answer(&mut call, question).await;
    assert_eq!(
        finished_run(&mut client, root_run.id).await.state,
        RunState::Completed
    );
    say(&mut child_call, ANSWER).await;

    // The root wakes for the answer, which says where it came from.
    let (call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let answer = newest_mail(&mut client, root.id).await;
    assert_eq!(answer.item.mail.kind, MailKind::Answer);
    assert_eq!(
        (answer.item.mail.from, answer.item.mail.reply_to),
        (child.id, Some(question))
    );
    assert_eq!(answer.item.mail.body, ANSWER);
    let context = answer.context.unwrap();
    assert!(context.captured);
    assert_eq!(context.origin, AgentMailOrigin::Agent);
    let text = texts(&body);
    let name = child_name(&mut client, child.id).await;
    assert!(
        text.contains(&format!(
            "answer {} from {name} (your child agent), replying to {}, captured from {name}'s final message",
            &answer.item.mail.id.to_string()[28..],
            &question.to_string()[28..]
        )),
        "{text}"
    );
    let run = active_run(&mut client, root.id).await;
    assert!(matches!(
        run_origin(&mut client, run.id).await.unwrap().trigger,
        AgentTurnTrigger::WaitResolved { .. } | AgentTurnTrigger::Mailbox { .. }
    ));
    acknowledge(&mut client, call, &run).await;
    root_is_idle(&mut client, &listener, root.id).await;
    let after = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(after.result, finished.result);
    // The answer was sent once.
    let answers = inbox(&mut client, root.id)
        .await
        .into_iter()
        .filter(|item| item.item.mail.kind == MailKind::Answer)
        .count();
    assert_eq!(answers, 1);
    daemon.stop().await;
}

/// A finished child answers its parent's waited-for question with `prose`
/// in its answer run. Returns the answer the parent woke for and the child's name.
async fn finished_child_answers(prose: &str) -> (AgentInboxItem, String) {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    // Leave room for both the incoming mail and the extra agent_result
    // requests so a handoff summary does not replace the result under test.
    let mut config = ExecutionConfig::qwen(
        &endpoint,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        262_144,
        4096,
    )
    .unwrap();
    config.max_active_runs = 64;
    config.inference_slots = 4;
    config.mail_limits.spacing_ms = 0;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, RESULT).await;
    let (call, _) = request(&listener).await;
    let run = active_run(&mut client, root.id).await;
    acknowledge(&mut client, call, &run).await;
    child_at(&mut client, child.id, AgentState::Complete).await;

    let root_run = start_turn(&mut client, &root).await;
    let (mut call, _) = request(&listener).await;
    let ask = json!({"agent_id": child.id, "question": QUESTION});
    reply(&mut call, &tool("ask", "agent_follow_up", ask)).await;
    let mut turns = turns_of(&listener, &[child.id, root.id]).await.into_iter();
    let (mut child_call, _) = turns.next().unwrap();
    let question = newest_mail(&mut client, child.id).await.item.mail.id;
    let (mut call, _) = turns.next().unwrap();
    wait_for_answer(&mut call, question).await;
    assert_eq!(
        finished_run(&mut client, root_run.id).await.state,
        RunState::Completed
    );
    say(&mut child_call, prose).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let answer = newest_mail(&mut client, root.id).await;
    assert_eq!(answer.item.mail.reply_to, Some(question));
    assert!(answer.context.as_ref().unwrap().captured);
    if prose.len() < 32 * 1024 {
        reply(
            &mut call,
            &silent_tool(
                "latest",
                "agent_result",
                json!({"agent_id":child.id,"latest_answer":true}),
            ),
        )
        .await;
        let (mut ask, body) = request(&listener).await;
        let result: Value =
            serde_json::from_str(&super::super::child_permissions::last_result(&body)).unwrap();
        assert!(prose.starts_with(result["latest_answer"].as_str().unwrap()));
        assert!(result["next_offset"].is_number());
        reply(
            &mut ask,
            &silent_tool("original", "agent_result", json!({"agent_id":child.id})),
        )
        .await;
        let (last, body) = request(&listener).await;
        let result: Value =
            serde_json::from_str(&super::super::child_permissions::last_result(&body)).unwrap();
        assert_eq!(result[3]["summary"], RESULT);
        call = last;
    }
    let name = child_name(&mut client, child.id).await;
    // A long answer may make the root compact its context before it replies.
    drop(client);
    daemon.stop().await;
    drop(call);
    (answer, name)
}

/// Long work reports can be read to the last byte, without repeating
/// tool calls, looking up transcript paths or reading an unrelated answer.
#[tokio::test]
async fn recover_a_long_child_report_in_pages() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start_config(Some(wide_config(&endpoint))).await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Give a long report.").await;
    let (mut call, _) = request(&listener).await;
    let ServerResult::MailboxSummary(active) = ask(
        &mut client,
        ClientAction::GetMailboxSummary {
            gent_secrets: false,
            session_id: root.id,
        },
    )
    .await
    else {
        panic!("mailbox")
    };
    let [row] = active.active_agents.as_slice() else {
        panic!("expected one child")
    };
    assert_eq!(row.agent_id, child.id);
    assert_eq!(row.name, child_name(&mut client, child.id).await);
    assert_eq!(row.state, AgentState::Running);
    assert!(row.run_id.is_some() && row.started_at_ms > 0);
    let report = format!("{}🦀 last finding", "Finding. ".repeat(1560));
    say(&mut call, &report).await;
    let (mut call, _) = request(&listener).await;
    let child = child_at(&mut client, child.id, AgentState::Complete).await;
    assert!(
        !child
            .result
            .as_ref()
            .unwrap()
            .summary
            .contains("last finding")
    );
    reply(
        &mut call,
        &silent_tool("first", "agent_result", json!({"agent_id":child.id})),
    )
    .await;
    let (mut call, body) = request(&listener).await;
    let first: Value =
        serde_json::from_str(&super::super::child_permissions::last_result(&body)).unwrap();
    let source = first[3]["source"].as_str().unwrap();
    let offset = first[3]["next_offset"].as_u64().unwrap();
    reply(
        &mut call,
        &silent_tool(
            "stale",
            "agent_result",
            json!({"agent_id":child.id,"source":"wrong","offset":offset}),
        ),
    )
    .await;
    let (mut call, body) = request(&listener).await;
    assert!(super::super::child_permissions::last_result(&body).contains("current agent_result"));
    // Keep the answer open between pages. Its incoming mail has advanced
    // the branch head but must leave the settled report's cursor valid.
    let ask = json!({"agent_id": child.id, "question": QUESTION});
    reply(&mut call, &silent_tool("ask", "agent_follow_up", ask)).await;
    let mut turns = turns_of(&listener, &[child.id, root.id]).await.into_iter();
    let (answer, _) = turns.next().unwrap();
    let (mut call, _) = turns.next().unwrap();
    reply(
        &mut call,
        &silent_tool(
            "rest",
            "agent_result",
            json!({"agent_id":child.id,"source":source,"offset":offset}),
        ),
    )
    .await;
    let (mut call, body) = request(&listener).await;
    let last: Value =
        serde_json::from_str(&super::super::child_permissions::last_result(&body)).unwrap();
    assert_eq!(
        first[3]["summary"].as_str().unwrap().to_owned() + last[3]["summary"].as_str().unwrap(),
        report
    );
    assert!(last[3].get("next_offset").is_none());
    say(&mut call, "Read to the end.").await;
    daemon.stop().await;
    drop(answer);
}

/// A long prose answer, which the journal keeps as a blob, is sent whole,
/// not as the preview or a summary's first 8,192 characters.
#[tokio::test]
async fn reply_capture_sends_a_long_answer_whole() {
    let prose = (0..500)
        .map(|line| format!("Line {line} of the explanation, with the value 42."))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(prose.len() > 20_000);
    let (answer, _) = finished_child_answers(&prose).await;
    assert_eq!(answer.item.mail.body, prose);
}

/// A prose answer longer than one message carries is cut there, and says
/// so and how to get the rest.
#[tokio::test]
async fn reply_capture_marks_an_answer_it_cut() {
    let prose = "The value is 42, as each measurement shows. ".repeat(2_000);
    let (answer, name) = finished_child_answers(&prose).await;
    let body = &answer.item.mail.body;
    assert!(body.len() <= 64 * 1024, "{}", body.len());
    let (kept, marker) = body.rsplit_once("\n\n").unwrap();
    assert!(prose.starts_with(kept));
    assert_eq!(
        marker,
        format!(
            "[Quip cut this answer after {} of its {} bytes, the most one message carries. Ask {name} for the rest.]",
            kept.len(),
            prose.len()
        )
    );
}

/// A child whose wait for its parent's answer timed out may carry on and
/// report: the turn it ends completes its assignment rather than waiting for
/// that answer again.
#[tokio::test]
async fn a_timed_out_answer_wait_lets_the_child_finish() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start_config(Some(wide_config(&endpoint))).await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Ask for the fixture value.").await;
    let (mut call, _) = request(&listener).await;
    ask_parent(&mut call, root.id).await;
    let mut turns = turns_of(&listener, &[child.id, root.id]).await.into_iter();
    let (mut child_call, _) = turns.next().unwrap();
    let question = inbox(&mut client, root.id)
        .await
        .into_iter()
        .find(|item| item.item.mail.kind == MailKind::Question)
        .unwrap()
        .item
        .mail
        .id;
    let wait = json!({"kind": "answer", "correlation_id": question, "timeout_seconds": 1});
    reply(&mut child_call, &silent_tool("wait", "agent_wait", wait)).await;
    let (mut root_call, _) = turns.next().unwrap();
    say(&mut root_call, "Thinking about it.").await;
    child_at(&mut client, child.id, AgentState::Waiting).await;

    let (mut call, body) = request(&listener).await;
    assert!(turn_of(&body, child.id));
    let text = texts(&body);
    assert!(text.contains("You no longer wait for it"), "{text}");
    say(&mut call, RESULT).await;
    let done = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(done.result.unwrap().summary, RESULT);
    let (call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert!(texts(&body).contains("completed its assignment"));
    let run = active_run(&mut client, root.id).await;
    acknowledge(&mut client, call, &run).await;
    daemon.stop().await;
}
