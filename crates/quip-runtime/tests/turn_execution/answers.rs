//! One-turn answer runs, pause causes and held mail, end to end.

use super::*;

const NEWS: &str = "The child has news for the root.";

/// A research child that completed its assignment, after its idle root
/// acknowledged the completion.
async fn finished_child(
    client: &mut Client,
    listener: &TcpListener,
    root: SessionId,
) -> AgentRecord {
    let child = spawn_research_child(client, root, "Report the fixture value.").await;
    let (mut call, body) = request(listener).await;
    assert!(from_child(&body));
    say(&mut call, RESULT).await;
    let (call, woken) = request(listener).await;
    assert!(!from_child(&woken));
    let run = active_run(client, root).await;
    acknowledge(client, call, &run).await;
    child_at(client, child.id, AgentState::Complete).await
}

/// Starts a user turn in the root and pauses it as Esc does, while its model
/// request is open.
async fn paused_root(client: &mut Client, listener: &TcpListener, root: &Session) -> Run {
    let run = start_turn(client, root).await;
    let (_call, body) = request(listener).await;
    assert!(!from_child(&body));
    pause_run(client, &run).await;
    let paused = finished_run(client, run.id).await;
    assert_eq!(paused.state, RunState::Paused);
    paused
}

async fn pause_run(client: &mut Client, run: &Run) {
    ask(
        client,
        ClientAction::CancelTurn(Box::new(CommandRequest::new(Command::RequestRunPause {
            lease: run.lease(),
        }))),
    )
    .await;
}

async fn resume_run(client: &mut Client, run: &Run) {
    ask(
        client,
        ClientAction::ResumeTurn(Box::new(CommandRequest::new(Command::ResumeRun {
            run_id: run.id,
            expected_epoch: run.epoch,
        }))),
    )
    .await;
}

/// The user pauses `child` as the TUI does, without stopping its turn.
async fn user_pause(client: &mut Client, parent: SessionId, child: AgentId) {
    user_pause_with(client, parent, child, false).await;
}

/// The user pauses `child`; `stop` also stops its turn now, as Esc does.
async fn user_pause_with(client: &mut Client, parent: SessionId, child: AgentId, stop: bool) {
    let record = agent(client, child).await;
    control(
        client,
        &AgentControlRequest {
            id: CommandId::new(),
            session_id: parent,
            command: AgentUserCommand::Pause {
                agent_id: child,
                expected_revision: record.revision,
                stop,
            },
        },
    )
    .await;
}

async fn agent(client: &mut Client, agent_id: AgentId) -> AgentRecord {
    let ServerResult::Agent(record) = ask(client, ClientAction::GetAgent { agent_id }).await else {
        panic!("expected agent {agent_id}");
    };
    *record
}

/// No provider request arrives for a while.
async fn quiet(listener: &TcpListener) {
    assert!(
        timeout(Duration::from_millis(150), listener.accept())
            .await
            .is_err(),
        "no turn may start"
    );
}

/// Acknowledges every root turn until no request arrives, then waits for the
/// root to be idle.
async fn settle_root(client: &mut Client, listener: &TcpListener, root: SessionId) {
    while let Ok((mut call, body)) = timeout(Duration::from_millis(300), request(listener)).await {
        assert!(!from_child(&body), "only the root may take a turn");
        say(&mut call, "Noted.").await;
    }
    bounded(async {
        while !client_idle(client, root).await {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

/// The session's live run once it is no longer executing.
async fn stopped_run(client: &mut Client, session_id: SessionId) -> Run {
    bounded(async {
        loop {
            if let ServerResult::ActiveRun(Some(run)) =
                ask(client, ClientAction::GetActiveRun { session_id }).await
                && !matches!(run.state, RunState::Running | RunState::Waiting)
            {
                break run;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

fn text(body: &Value) -> String {
    body["messages"].to_string()
}

/// D1: mail to a root the user paused waits for the user, and the sender is
/// told so. The user's resume reads it.
#[tokio::test]
async fn user_paused_root_holds_mail_visibly() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    let run = paused_root(&mut client, &listener, &root).await;

    let held = user_mail(&mut client, (child.id, root.id), MailKind::Update, NEWS).await;
    let delivery = held.delivery.expect("the receipt records its delivery");
    assert_eq!(
        delivery.decision,
        DeliveryDecision::Held {
            reason: HoldReason::UserPaused
        }
    );
    assert!(
        delivery.text.starts_with("Sent and held: ")
            && delivery.text.contains("is paused by the user"),
        "{}",
        delivery.text
    );
    quiet(&listener).await;
    let cursor = mailbox(&mut client, root.id).await;
    assert!(cursor.consumed < cursor.accepted, "{cursor:?}");

    resume_run(&mut client, &run).await;
    let (mut call, body) = request(&listener).await;
    assert_model_mail(&body, NEWS, AgentMailOrigin::User);
    say(&mut call, "Noted.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

/// With `agents.mail.paused_root = "one_turn"`, a question to the paused
/// root starts one answer run, and the root's turn stays paused after it.
#[tokio::test]
async fn paused_root_one_turn_option_answers_once() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let mut config = concurrent_config(&endpoint);
    config.agents.mail.paused_root = PausedRootMail::OneTurn;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    let run = paused_root(&mut client, &listener, &root).await;

    let asked = user_mail(
        &mut client,
        (child.id, root.id),
        MailKind::Question,
        QUESTION,
    )
    .await;
    let delivery = asked.delivery.unwrap();
    assert_eq!(delivery.decision, DeliveryDecision::Wake);
    assert!(
        delivery.text.contains("answers in one turn"),
        "{}",
        delivery.text
    );
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert_model_mail(&body, QUESTION, AgentMailOrigin::User);
    assert!(
        text(&body).contains("You are paused by the user. Quip woke you for one turn"),
        "{}",
        text(&body)
    );
    say(&mut call, "The value is 42; I continue when resumed.").await;
    let returned = stopped_run(&mut client, root.id).await;
    assert_eq!((returned.id, returned.state), (run.id, RunState::Paused));
    quiet(&listener).await;

    // The user's resume continues the turn it paused.
    resume_run(&mut client, &returned).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

/// An interrupted root holds mail until the user resumes its turn, and the
/// sender reads that action.
#[tokio::test]
async fn interrupted_root_holds_mail_with_its_action() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    let run = start_turn(&mut client, &root).await;
    let pending = request(&listener).await;
    // The daemon stops without pausing the turn, as a crash does.
    drop(client);
    drop(daemon);
    sleep(Duration::from_millis(50)).await;
    drop(pending);

    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let interrupted = get_run(&mut client, run.id).await;
    assert_eq!(interrupted.state, RunState::Interrupted);
    let held = user_mail(&mut client, (child.id, root.id), MailKind::Update, NEWS).await;
    let delivery = held.delivery.unwrap();
    assert_eq!(
        delivery.decision,
        DeliveryDecision::Held {
            reason: HoldReason::Interrupted
        }
    );
    assert!(
        delivery
            .text
            .contains("was interrupted and waits for the user to resume it"),
        "{}",
        delivery.text
    );
    quiet(&listener).await;
    resume_run(&mut client, &interrupted).await;
    let (mut call, body) = request(&listener).await;
    assert_model_mail(&body, NEWS, AgentMailOrigin::User);
    say(&mut call, "Noted.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

/// The parent's interrupt stops the child at its boundary. A question
/// wakes the paused child for one answer run, after which it stays paused
/// until the parent's follow-up resumes it.
#[tokio::test]
async fn paused_child_answers_in_one_turn_and_stays_paused() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (_child_call, body) = request(&listener).await;
    assert!(from_child(&body));
    start_turn(&mut client, &root).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    reply(
        &mut call,
        &tool(
            "interrupt",
            "agent_interrupt",
            json!({"agent_id": child.id}),
        ),
    )
    .await;
    let (mut root_call, _) = request(&listener).await;
    let paused = child_at(&mut client, child.id, AgentState::Paused).await;
    assert_eq!(paused.paused_by(), Some(PauseCause::Parent));
    assert_eq!(
        stopped_run(&mut client, child.id).await.state,
        RunState::Paused
    );

    let arguments = json!({"recipient": child.id, "kind": "question", "body": QUESTION});
    reply(&mut root_call, &send_call("ask", arguments)).await;
    let ((mut root_call, root_body), (mut child_call, child_body)) =
        parent_and_child(&listener).await;
    assert!(
        text(&root_body).contains("is paused and answers in one turn"),
        "{}",
        text(&root_body)
    );
    assert_model_mail(&child_body, QUESTION, AgentMailOrigin::Agent);
    assert!(
        text(&child_body).contains("You are paused by your parent. Quip woke you for one turn"),
        "{}",
        text(&child_body)
    );
    let question = newest_mail(&mut client, child.id).await.item.mail.id;
    reply(
        &mut child_call,
        &send_call(
            "answer",
            json!({"recipient": root.id, "kind": "answer", "body": ANSWER, "reply_to": question}),
        ),
    )
    .await;
    let (mut child_call, body) = request(&listener).await;
    assert!(from_child(&body));
    say(&mut child_call, "Answered.").await;
    assert_eq!(
        stopped_run(&mut client, child.id).await.state,
        RunState::Paused
    );
    assert_eq!(
        child_at(&mut client, child.id, AgentState::Paused)
            .await
            .paused_by(),
        Some(PauseCause::Parent)
    );

    // The parent's follow-up resumes the child it interrupted.
    reply(
        &mut root_call,
        &tool("follow", "agent_follow_up", json!({"agent_id": child.id})),
    )
    .await;
    let ((mut root_call, root_body), (mut child_call, _)) = parent_and_child(&listener).await;
    assert!(
        text(&root_body).contains("it continues its assignment"),
        "{}",
        text(&root_body)
    );
    assert_model_mail(&root_body, ANSWER, AgentMailOrigin::Agent);
    say(&mut child_call, RESULT).await;
    say(&mut root_call, "Noted.").await;
    let completed = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(completed.result.unwrap().summary, RESULT);
    settle_root(&mut client, &listener, root.id).await;
    daemon.stop().await;
}

/// The parent cannot undo the user's pause; it reads what it can do instead.
#[tokio::test]
async fn parent_cannot_resume_a_user_paused_child() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (_child_call, _) = request(&listener).await;
    user_pause(&mut client, root.id, child.id).await;
    let paused = child_at(&mut client, child.id, AgentState::Paused).await;
    assert_eq!(paused.paused_by(), Some(PauseCause::User));
    // The idle root hears about the pause and tries to resume the child.
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert!(
        text(&body).contains("was paused by the user"),
        "{}",
        text(&body)
    );
    reply(
        &mut call,
        &tool("follow", "agent_follow_up", json!({"agent_id": child.id})),
    )
    .await;
    let (mut call, body) = request(&listener).await;
    assert!(
        text(&body).contains("was paused by the user. Send it mail to ask something"),
        "{}",
        text(&body)
    );
    say(&mut call, "I will ask the user.").await;
    settle_root(&mut client, &listener, root.id).await;
    assert_eq!(
        child_at(&mut client, child.id, AgentState::Paused).await,
        paused
    );
    daemon.stop().await;
}

/// A finished child answers a question in one turn; its recorded result is
/// unchanged.
#[tokio::test]
async fn finished_child_answers_and_keeps_its_result_byte_identical() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    let recorded = serde_json::to_vec(&child.result).unwrap();

    let asked = user_mail(
        &mut client,
        (root.id, child.id),
        MailKind::Question,
        QUESTION,
    )
    .await;
    let delivery = asked.delivery.unwrap();
    assert!(
        delivery
            .text
            .contains("finished; it answers in one turn and its result stays as recorded"),
        "{}",
        delivery.text
    );
    let (mut call, body) = request(&listener).await;
    assert!(from_child(&body));
    assert_model_mail(&body, QUESTION, AgentMailOrigin::User);
    assert!(
        text(&body).contains("You finished your assignment (complete)"),
        "{}",
        text(&body)
    );
    reply(
        &mut call,
        &send_call(
            "answer",
            json!({
                "recipient": root.id, "kind": "answer", "body": ANSWER,
                "reply_to": asked.item.mail.id,
            }),
        ),
    )
    .await;
    let (mut call, body) = request(&listener).await;
    assert!(from_child(&body));
    say(
        &mut call,
        "A different summary that must not replace the result.",
    )
    .await;
    settle_root(&mut client, &listener, root.id).await;
    let after = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(serde_json::to_vec(&after.result).unwrap(), recorded);
    let cursor = mailbox(&mut client, root.id).await;
    assert_eq!(cursor.consumed, cursor.accepted);
    daemon.stop().await;
}

/// A restart during an answer run resumes the answer run, and the child's
/// turn returns to paused after it.
#[tokio::test]
async fn restart_during_an_answer_run_resumes_it_and_returns_to_paused() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (_child_call, _) = request(&listener).await;
    user_pause(&mut client, root.id, child.id).await;
    child_at(&mut client, child.id, AgentState::Paused).await;
    settle_root(&mut client, &listener, root.id).await;
    let paused_run = stopped_run(&mut client, child.id).await;
    assert_eq!(paused_run.state, RunState::Paused);

    let asked = user_mail(
        &mut client,
        (root.id, child.id),
        MailKind::Question,
        QUESTION,
    )
    .await;
    assert!(
        asked
            .delivery
            .unwrap()
            .text
            .contains("is paused and answers in one turn")
    );
    let pending = request(&listener).await;
    assert!(from_child(&pending.1));
    drop(client);
    daemon.stop().await;
    drop(pending);

    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let (mut call, body) = request(&listener).await;
    assert!(from_child(&body));
    assert_model_mail(&body, QUESTION, AgentMailOrigin::User);
    say(&mut call, "The value is 42.").await;
    let returned = stopped_run(&mut client, child.id).await;
    assert_eq!(
        (returned.id, returned.state),
        (paused_run.id, RunState::Paused)
    );
    let paused = child_at(&mut client, child.id, AgentState::Paused).await;
    assert_eq!(paused.paused_by(), Some(PauseCause::User));
    quiet(&listener).await;
    daemon.stop().await;
}

/// The user's pause of a root stops its running child at the child's next
/// boundary, and the user's resume of the root signals the scheduler, which
/// resumes the child.
#[tokio::test]
async fn ancestor_pause_stops_descendants_at_their_boundary_and_resumes_them() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (_child_call, body) = request(&listener).await;
    assert!(from_child(&body));
    let run = paused_root(&mut client, &listener, &root).await;
    let paused = child_at(&mut client, child.id, AgentState::Paused).await;
    assert_eq!(paused.paused_by(), Some(PauseCause::Ancestor));
    assert_eq!(
        stopped_run(&mut client, child.id).await.state,
        RunState::Paused
    );
    quiet(&listener).await;

    resume_run(&mut client, &run).await;
    let ((mut root_call, _), (mut child_call, _)) = parent_and_child(&listener).await;
    say(&mut child_call, RESULT).await;
    say(&mut root_call, "Noted.").await;
    let completed = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(completed.result.unwrap().summary, RESULT);
    settle_root(&mut client, &listener, root.id).await;
    daemon.stop().await;
}

/// The user's Esc on a child stops its turn now; a question still wakes it
/// for one answer run, after which it stays paused by the user.
#[tokio::test]
async fn esc_paused_child_answers_in_one_turn_and_stays_paused() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (_child_call, _) = request(&listener).await;
    user_pause_with(&mut client, root.id, child.id, true).await;
    let paused = child_at(&mut client, child.id, AgentState::Paused).await;
    assert_eq!(paused.paused_by(), Some(PauseCause::User));
    let stopped = stopped_run(&mut client, child.id).await;
    assert_eq!(stopped.state, RunState::Paused);
    settle_root(&mut client, &listener, root.id).await;

    user_mail(
        &mut client,
        (root.id, child.id),
        MailKind::Question,
        QUESTION,
    )
    .await;
    let (mut call, body) = request(&listener).await;
    assert!(from_child(&body));
    assert_model_mail(&body, QUESTION, AgentMailOrigin::User);
    assert!(
        text(&body).contains("You are paused by the user. Quip woke you for one turn"),
        "{}",
        text(&body)
    );
    say(&mut call, "The value is 42.").await;
    let returned = stopped_run(&mut client, child.id).await;
    assert_eq!(
        (returned.id, returned.state),
        (stopped.id, RunState::Paused)
    );
    assert_eq!(
        child_at(&mut client, child.id, AgentState::Paused)
            .await
            .paused_by(),
        Some(PauseCause::User)
    );
    quiet(&listener).await;
    daemon.stop().await;
}
