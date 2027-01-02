//! One-turn answer runs, pause causes and held mail, end to end.

use super::*;

const NEWS: &str = "The child has news for the root.";

/// A research child that completed its assignment, after its idle root
/// acknowledged the completion.
pub(super) async fn finished_child(
    client: &mut Client,
    listener: &TcpListener,
    root: SessionId,
) -> AgentRecord {
    reported_child(client, listener, root, AgentState::Complete).await
}

async fn reported_child(
    client: &mut Client,
    listener: &TcpListener,
    root: SessionId,
    state: AgentState,
) -> AgentRecord {
    let child = spawn_research_child(client, root, "Report the fixture value.").await;
    let (mut call, body) = request(listener).await;
    assert!(from_child(&body));
    // An empty final message leaves no report and fails the assignment.
    say(
        &mut call,
        if state == AgentState::Failed {
            ""
        } else {
            RESULT
        },
    )
    .await;
    let (call, woken) = request(listener).await;
    assert!(!from_child(&woken));
    let run = active_run(client, root).await;
    acknowledge(client, call, &run).await;
    child_at(client, child.id, state).await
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

pub(super) async fn pause_run(client: &mut Client, run: &Run) {
    ask(
        client,
        ClientAction::CancelTurn(Box::new(CommandRequest::new(Command::RequestRunPause {
            lease: run.lease(),
        }))),
    )
    .await;
}

pub(super) async fn resume_run(client: &mut Client, run: &Run) {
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
pub(super) async fn user_pause(client: &mut Client, parent: SessionId, child: AgentId) {
    user_pause_with(client, parent, child, false).await;
}

/// The user pauses `child`; `stop` also stops its turn now, as Esc does.
pub(super) async fn user_pause_with(
    client: &mut Client,
    parent: SessionId,
    child: AgentId,
    stop: bool,
) {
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

pub(super) async fn agent(client: &mut Client, agent_id: AgentId) -> AgentRecord {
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

/// Acknowledges every root turn until the root is idle with its mail read.
pub(super) async fn settle_root(client: &mut Client, listener: &TcpListener, root: SessionId) {
    bounded(async {
        loop {
            match request_within(listener, Duration::from_millis(100)).await {
                Some((mut call, body)) => {
                    assert!(!from_child(&body), "only the root may take a turn");
                    say(&mut call, "Noted.").await;
                }
                None => {
                    let cursor = mailbox(client, root).await;
                    if cursor.consumed == cursor.accepted && client_idle(client, root).await {
                        break;
                    }
                }
            }
        }
    })
    .await;
}

/// The session's live run once it is no longer executing.
pub(super) async fn stopped_run(client: &mut Client, session_id: SessionId) -> Run {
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

pub(super) fn text(body: &Value) -> String {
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
    let ServerResult::ActiveRun(Some(answer)) = ask(
        &mut client,
        ClientAction::GetActiveRun {
            session_id: root.id,
        },
    )
    .await
    else {
        panic!("expected the one-turn answer");
    };
    let ServerResult::TurnPreview(Some(preview)) = ask(
        &mut client,
        ClientAction::GetTurnPreview {
            run_id: answer.id,
            after: None,
        },
    )
    .await
    else {
        panic!("expected its preview");
    };
    assert_eq!(preview.phase, TurnPhase::Generating);
    assert!(!preview.steerable);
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

/// A root whose turn the provider refused is blocked; mail to it waits for
/// the user and tells the sender why, and the user's resume reads it.
#[tokio::test]
async fn blocked_root_holds_mail_with_its_action() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    let run = start_turn(&mut client, &root).await;
    let (mut call, _) = request(&listener).await;
    let body = r#"{"error":{"message":"the fixture refuses this request"}}"#;
    let response = format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    call.write_all(response.as_bytes()).await.unwrap();
    call.shutdown().await.unwrap();
    let stopped = finished_run(&mut client, run.id).await;
    assert_eq!(stopped.state, RunState::Blocked);
    let held = user_mail(&mut client, (child.id, root.id), MailKind::Update, NEWS).await;
    let delivery = held.delivery.unwrap();
    assert_eq!(
        delivery.decision,
        DeliveryDecision::Held {
            reason: HoldReason::Blocked {
                reason: stopped.reason.clone().unwrap()
            }
        }
    );
    assert!(
        delivery
            .text
            .contains("is blocked (InvalidRequest: the fixture refuses this request)"),
        "{}",
        delivery.text
    );
    quiet(&listener).await;
    resume_run(&mut client, &stopped).await;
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
            json!({"agent_id": child.id, "mode": "pause"}),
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
        &silent_tool("follow", "agent_follow_up", json!({"agent_id": child.id})),
    )
    .await;
    let ((mut root_call, root_body), (mut child_call, child_body)) =
        parent_and_child(&listener).await;
    assert!(
        text(&root_body).contains("it continues its assignment"),
        "{}",
        text(&root_body)
    );
    assert_model_mail(&root_body, ANSWER, AgentMailOrigin::Agent);
    // The resumed run reads that its pause ended, after the answer run.
    let resumed = text(&child_body);
    let note = "Your parent resumed you. Continue your assignment.";
    assert_eq!(resumed.matches(note).count(), 1, "{resumed}");
    assert!(
        resumed.rfind(note) > resumed.rfind("Answered."),
        "{resumed}"
    );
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
        &silent_tool("follow", "agent_follow_up", json!({"agent_id": child.id})),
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

#[tokio::test]
async fn a_direct_parent_question_gets_one_prose_answer_and_leaves_the_child_closed() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    let asked = user_mail(
        &mut client,
        (root.id, child.id),
        MailKind::Question,
        QUESTION,
    )
    .await;
    let (mut answer, body) = request(&listener).await;
    assert!(from_child(&body));
    assert_model_mail(&body, QUESTION, AgentMailOrigin::User);
    say(&mut answer, ANSWER).await;

    let (call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert_model_mail(&body, ANSWER, AgentMailOrigin::Agent);
    assert_captured(&mut client, (root.id, child.id), asked.item.mail.id).await;
    let run = active_run(&mut client, root.id).await;
    acknowledge(&mut client, call, &run).await;
    let after = agent(&mut client, child.id).await;
    assert_eq!(after.state, AgentState::Complete);
    assert_eq!(after.result, child.result);
    for session_id in [root.id, child.id] {
        let ServerResult::MailboxSummary(view) = ask(
            &mut client,
            ClientAction::GetMailboxSummary {
                gent_secrets: false,
                session_id,
            },
        )
        .await
        else {
            panic!("expected a mailbox summary");
        };
        assert!(view.active_agents.is_empty());
        assert_eq!(view.open_questions, 0);
    }
    quiet(&listener).await;
    daemon.stop().await;
}

/// The parent explicitly asks for one answer, then ends its turn without
/// registering a wait. A prose-only response still reaches it once.
#[tokio::test]
async fn a_parent_gets_a_completed_childs_prose_without_registering_a_wait() {
    parent_reply_without_wait(AgentState::Complete).await;
}

#[tokio::test]
async fn one_explicit_reply_leaves_the_original_failed_assignment_closed() {
    parent_reply_without_wait(AgentState::Failed).await;
}

async fn parent_reply_without_wait(state: AgentState) {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = reported_child(&mut client, &listener, root.id, state).await;
    let run = start_turn(&mut client, &root).await;
    let (mut call, _) = request(&listener).await;
    let follow = json!({"agent_id": child.id, "question": QUESTION});
    reply(&mut call, &tool("ask", "agent_follow_up", follow)).await;
    let ((parent, _), (mut answer, body)) = parent_and_child(&listener).await;
    assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
    let question = newest_mail(&mut client, child.id).await.item.mail.id;
    acknowledge(&mut client, parent, &run).await;
    say(&mut answer, ANSWER).await;

    let (call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert_model_mail(&body, ANSWER, AgentMailOrigin::Agent);
    assert_captured(&mut client, (root.id, child.id), question).await;
    let run = active_run(&mut client, root.id).await;
    acknowledge(&mut client, call, &run).await;
    let after = agent(&mut client, child.id).await;
    assert_eq!(after, child);
    quiet(&listener).await;
    daemon.stop().await;
}

/// The tools an answer run's framing names when it may only use mail.
const MAIL_ONLY_TOOLS: &str = "agent_send (update, question, answer), read_history, agent_list, agent_result and agent_mail_read";

/// The project instruction in the directory the root runs in, which a
/// request's system prompt carries only when its run executes there.
const ROOT_RULE: &str = "root-directory-rule";

/// The project instruction in a root's stored directory once it is back.
const STORED_RULE: &str = "stored-directory-rule";

/// Points `chat` at `directory` in place of its stored directory.
pub(super) async fn override_cwd(
    client: &mut Client,
    chat: &Session,
    directory: &std::path::Path,
    descendants: bool,
) {
    let expected_revision = crate::environment::current(client, chat)
        .await
        .metadata_revision;
    crate::environment::change_binding(
        client,
        Command::SetSessionCwdOverride {
            session_id: chat.id,
            expected_revision,
            cwd: Some(directory.to_str().unwrap().into()),
            descendants,
        },
    )
    .await
    .unwrap();
}

/// A root whose stored directory is gone and which runs in an override
/// that holds [`ROOT_RULE`], returned with that override.
pub(super) async fn overridden_root(
    fixture: &Fixture,
    client: &mut Client,
    name: &str,
) -> (Session, PathBuf) {
    let gone = fixture.cwd.join("gone");
    fs::create_dir(&gone).unwrap();
    let root = crate::environment::chat_in(fixture, client, &gone).await;
    fs::remove_dir(&gone).unwrap();
    let directory = fixture.cwd.join(name);
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("AGENTS.md"), ROOT_RULE).unwrap();
    override_cwd(client, &root, &directory, true).await;
    (root, directory)
}

/// The user asks the finished `child`, whose own directory is gone; it
/// answers in one turn with mail tools only, in the directory that holds
/// [`ROOT_RULE`], and the root reads the answer.
async fn answers_with_mail_only(
    client: &mut Client,
    listener: &TcpListener,
    root: SessionId,
    child: AgentId,
) {
    answer_with_mail_only(client, listener, (root, child), ROOT_RULE).await;
    settle_root(client, listener, root).await;
    child_at(client, child, AgentState::Complete).await;
}

/// The user asks the finished `child`, whose own directory is gone; it
/// answers in one turn with mail tools only, in the directory whose project
/// instruction is `rule`.
async fn answer_with_mail_only(
    client: &mut Client,
    listener: &TcpListener,
    (root, child): (SessionId, AgentId),
    rule: &str,
) {
    let asked = user_mail(client, (root, child), MailKind::Question, QUESTION).await;
    let (mut call, body) = request(listener).await;
    assert!(from_child(&body));
    assert_model_mail(&body, QUESTION, AgentMailOrigin::User);
    let context = text(&body);
    assert!(context.contains(MAIL_ONLY_TOOLS), "{context}");
    for other in [ROOT_RULE, STORED_RULE] {
        assert_eq!(context.contains(other), other == rule, "{other}: {context}");
    }
    reply(
        &mut call,
        &send_call(
            "answer",
            json!({
                "recipient": root, "kind": "answer", "body": ANSWER,
                "reply_to": asked.item.mail.id,
            }),
        ),
    )
    .await;
    let (mut call, body) = request(listener).await;
    assert!(from_child(&body));
    say(&mut call, "Answered.").await;
}

/// Records, in the journal of a stopped daemon, a worktree child of `root`
/// that completed, as its controller records a report, and returns it with
/// its worktree.
fn record_finished_worktree_child(fixture: &Fixture, root: SessionId) -> (SessionId, PathBuf) {
    let child = SessionId::new();
    let worktree = fixture
        .cwd
        .parent()
        .unwrap()
        .join(format!("worktree-{child}"));
    fs::create_dir(&worktree).unwrap();
    let mut store = quip_store::Store::open(fixture.paths.database()).unwrap();
    let blobs = quip_store::BlobStore::open(fixture.paths.state.join("blobs")).unwrap();
    let policy = quip_store::AgentPolicy::new("fixture-qwen".into());
    let spawn = AgentCommand::Spawn(Box::new(SpawnAgent {
        context: None,
        effort: None,
        reason: None,
        id: child,
        parent_id: root,
        branch_id: BranchId::new(),
        parent_goal: None,
        name: "Child".into(),
        objective: "Change the fixture in a worktree of its own.".into(),
        model: None,
        permissions: AgentPermissions {
            files: AgentFileAccess::ReadWrite,
            shell: true,
            browser: false,
            spawn: false,
        },
        workspace: AgentWorkspace::Worktree {
            directory: worktree.to_str().unwrap().into(),
            branch: format!("quip/{child}"),
            base_commit: "a".repeat(40),
        },
    }));
    let complete = AgentCommand::Update {
        id: child,
        expected_revision: 1,
        state: AgentState::Complete,
        reason: None,
        result: Some(Box::new(AgentResult {
            summary: RESULT.into(),
            commit: None,
            diff: None,
            checks: Vec::new(),
            changed_paths: Vec::new(),
            unresolved: Vec::new(),
        })),
    };
    let now = quip_runtime::now_ms();
    for (actor, command, at) in [
        (quip_store::AgentActor::User, spawn, now),
        (quip_store::AgentActor::Controller, complete, now + 1),
    ] {
        let request = AgentRequest {
            id: CommandId::new(),
            command,
        };
        store
            .execute_agent(&request, actor, &policy, &blobs, at)
            .unwrap();
    }
    (child, worktree)
}

/// A finished worktree child whose worktree is gone answers from its
/// root's override while the root's stored directory is missing.
#[tokio::test]
async fn finished_worktree_child_answers_from_its_roots_override() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let (root, _) = overridden_root(&fixture, &mut client, "override").await;
    drop(client);
    daemon.stop().await;

    // The child completes in a worktree of its own, and its worktree is
    // removed afterwards.
    let (child, worktree) = record_finished_worktree_child(&fixture, root.id);
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    // The root reads the child's completion.
    settle_root(&mut client, &listener, root.id).await;
    fs::remove_dir(&worktree).unwrap();

    answers_with_mail_only(&mut client, &listener, root.id, child).await;
    daemon.stop().await;
}

/// A finished child whose inherited override is gone answers from its
/// root's current override, not from its own.
#[tokio::test]
async fn finished_child_whose_inherited_override_is_gone_answers_from_its_roots_override() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let (root, second) = overridden_root(&fixture, &mut client, "second").await;
    // The root runs in another override when it starts a research child,
    // which inherits that override.
    let first = fixture.cwd.join("first");
    fs::create_dir(&first).unwrap();
    override_cwd(&mut client, &root, &first, true).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    let ServerResult::Session(session) = ask(
        &mut client,
        ClientAction::GetSession {
            session_id: child.id,
        },
    )
    .await
    else {
        panic!("expected the child's chat");
    };
    assert_eq!(session.effective_cwd(), first.to_str().unwrap());
    // The root moves back alone, and the child's directory goes away.
    override_cwd(&mut client, &root, &second, false).await;
    fs::remove_dir(&first).unwrap();

    answers_with_mail_only(&mut client, &listener, root.id, child.id).await;
    daemon.stop().await;
}

/// A finished worktree child whose worktree is gone answers from its root's
/// stored directory once that is back and the override the root still has
/// is gone, before any client clears that override.
#[tokio::test]
async fn finished_worktree_child_answers_from_its_roots_stored_directory_past_a_stale_override() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let (root, directory) = overridden_root(&fixture, &mut client, "override").await;
    drop(client);
    daemon.stop().await;
    let (child, worktree) = record_finished_worktree_child(&fixture, root.id);
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    settle_root(&mut client, &listener, root.id).await;
    fs::remove_dir(&worktree).unwrap();
    // The root's stored directory comes back and its override goes away.
    let stored = PathBuf::from(&root.cwd);
    fs::create_dir(&stored).unwrap();
    fs::write(stored.join("AGENTS.md"), STORED_RULE).unwrap();
    fs::remove_dir_all(&directory).unwrap();
    assert_eq!(
        quip_runtime::turn::directory(&crate::environment::current(&mut client, &root).await),
        quip_runtime::turn::Directory::Stored {
            stale_override: true
        }
    );

    answer_with_mail_only(&mut client, &listener, (root.id, child), STORED_RULE).await;
    // The root reads the answer once a client clears its override, as the
    // next attach does.
    let expected_revision = crate::environment::current(&mut client, &root)
        .await
        .metadata_revision;
    crate::environment::change_binding(
        &mut client,
        Command::SetSessionCwdOverride {
            session_id: root.id,
            expected_revision,
            cwd: None,
            descendants: true,
        },
    )
    .await
    .unwrap();
    settle_root(&mut client, &listener, root.id).await;
    child_at(&mut client, child, AgentState::Complete).await;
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

/// The user's resume during an answer run takes effect after it: the answer
/// run ends, and the resumed run reads that its pause ended and continues the
/// assignment.
#[tokio::test]
async fn resume_during_an_answer_run_continues_after_it() {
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

    user_mail(
        &mut client,
        (root.id, child.id),
        MailKind::Question,
        QUESTION,
    )
    .await;
    let (mut call, body) = request(&listener).await;
    assert!(from_child(&body));
    assert!(
        text(&body).contains("You are paused by the user. Quip woke you for one turn"),
        "{}",
        text(&body)
    );
    let paused = agent(&mut client, child.id).await;
    control(
        &mut client,
        &AgentControlRequest {
            id: CommandId::new(),
            session_id: root.id,
            command: AgentUserCommand::Resume {
                agent_id: child.id,
                expected_revision: paused.revision,
            },
        },
    )
    .await;
    say(&mut call, "The value is 42.").await;
    let (mut call, body) = next_child_request(&listener).await;
    let resumed = text(&body);
    let note = "Your pause ended. Continue your assignment.";
    assert_eq!(resumed.matches(note).count(), 1, "{resumed}");
    assert!(
        resumed.rfind(note) > resumed.rfind("The value is 42."),
        "{resumed}"
    );
    assert_eq!(active_run(&mut client, child.id).await.id, paused_run.id);
    say(&mut call, RESULT).await;
    let completed = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(completed.result.unwrap().summary, RESULT);
    settle_root(&mut client, &listener, root.id).await;
    daemon.stop().await;
}

/// A stop escalates the user's pause already in place: the turn that pause
/// let run to its boundary stops now.
#[tokio::test]
async fn pause_with_stop_escalates_a_pause_in_place() {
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
    // The child's model request is still open, so its turn runs on.
    let running = active_run(&mut client, child.id).await;
    assert!(running.pause_requested);
    assert_eq!(running.state, RunState::Running);

    user_pause_with(&mut client, root.id, child.id, true).await;
    let stopped = stopped_run(&mut client, child.id).await;
    assert_eq!((stopped.id, stopped.state), (running.id, RunState::Paused));
    let still = agent(&mut client, child.id).await;
    assert_eq!(
        (still.state, still.paused_by(), still.revision),
        (AgentState::Paused, Some(PauseCause::User), paused.revision)
    );
    settle_root(&mut client, &listener, root.id).await;
    daemon.stop().await;
}

/// An answer run that ended before a stop, whose turn the controller had
/// not settled, is settled at the restart; its run keeps the user's pause.
#[tokio::test]
async fn restart_after_an_answer_run_ended_keeps_the_pause() {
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
    user_mail(
        &mut client,
        (root.id, child.id),
        MailKind::Question,
        QUESTION,
    )
    .await;
    let pending = request(&listener).await;
    assert!(from_child(&pending.1));
    let model = agent(&mut client, child.id).await.model;
    drop(client);
    daemon.stop().await;
    drop(pending);

    // The answer run's executor answered and ended it; the stop came before
    // the controller settled its turn.
    {
        let mut store = quip_store::Store::open(fixture.paths.database()).unwrap();
        let quip_store::AgentClaim::Started(answer) =
            store.try_claim_agent_turn(child.id, &model, 1).unwrap()
        else {
            panic!("expected the interrupted answer run");
        };
        assert_eq!(answer.run.id, paused_run.id);
        let branch = store.get_branch(child.branch_id).unwrap();
        for command in [
            Command::AppendNode {
                session_id: child.id,
                branch_id: child.branch_id,
                expected_revision: branch.context_revision,
                id: NodeId::new(),
                payload: NodePayload::Message(Message::text(Role::Assistant, "The value is 42.")),
                lease: Some(answer.run.lease()),
                consume_mail: None,
            },
            Command::EndAnswerRun {
                lease: answer.run.lease(),
            },
        ] {
            store.execute(&CommandRequest::new(command), 2).unwrap();
        }
        assert_eq!(
            store.get_run(paused_run.id).unwrap().state,
            RunState::Paused
        );
    }

    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    quiet(&listener).await;
    let run = get_run(&mut client, paused_run.id).await;
    assert_eq!(
        (run.state, run.pause_reason.as_deref()),
        (RunState::Paused, Some("user"))
    );
    let paused = agent(&mut client, child.id).await;
    assert_eq!(paused.paused_by(), Some(PauseCause::User));
    let cursor = mailbox(&mut client, child.id).await;
    assert_eq!(cursor.read, cursor.accepted);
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
    let ((mut root_call, _), (mut child_call, child_body)) = parent_and_child(&listener).await;
    assert!(
        text(&child_body).contains("The chat above you was resumed, so you are resumed too."),
        "{}",
        text(&child_body)
    );
    say(&mut child_call, RESULT).await;
    say(&mut root_call, "Noted.").await;
    let completed = child_at(&mut client, child.id, AgentState::Complete).await;
    assert_eq!(completed.result.unwrap().summary, RESULT);
    settle_root(&mut client, &listener, root.id).await;
    daemon.stop().await;
}

/// A child waiting to retry a failed model request stops when its root
/// pauses: the pause ends the backoff, the child pauses with its retry
/// cancelled, and no retried request is sent.
#[tokio::test]
async fn ancestor_pause_stops_a_child_during_its_retry_backoff() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let mut config = concurrent_config(&endpoint);
    // A backoff that outlasts the test unless the pause ends it.
    config.retry = quip_runtime::RetryPolicy {
        base_delay_ms: 60_000,
        max_delay_ms: 60_000,
        ..quip_runtime::RetryPolicy::BASELINE
    };
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (mut child_call, body) = request(&listener).await;
    assert!(from_child(&body));
    goals::unavailable(&mut child_call).await;
    let waiting = bounded(async {
        loop {
            let run = active_run(&mut client, child.id).await;
            if run.state == RunState::Waiting {
                break run;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(matches!(
        waiting.model_retry.as_ref().unwrap().status,
        ModelRetryStatus::Scheduled { .. }
    ));

    paused_root(&mut client, &listener, &root).await;
    let paused = child_at(&mut client, child.id, AgentState::Paused).await;
    assert_eq!(paused.paused_by(), Some(PauseCause::Ancestor));
    let stopped = stopped_run(&mut client, child.id).await;
    assert_eq!((stopped.id, stopped.state), (waiting.id, RunState::Paused));
    let retry = stopped.model_retry.unwrap();
    assert_eq!(
        (retry.attempt, retry.status),
        (1, ModelRetryStatus::Cancelled)
    );
    quiet(&listener).await;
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

async fn create_goal(client: &mut Client, session_id: SessionId) -> GoalId {
    let request = GoalRequest {
        id: CommandId::new(),
        session_id,
        command: GoalUserCommand::Create {
            spec: GoalSpec {
                objective: "Review the fixture and write a concise summary.".into(),
                criteria: vec!["Cover the fixture's result.".into()],
            },
        },
    };
    let ServerResult::GoalCommand(_) =
        ask(client, ClientAction::GoalCommand(Box::new(request.clone()))).await
    else {
        panic!("expected goal receipt");
    };
    GoalId(request.id.0)
}

async fn goal_view(client: &mut Client, session_id: SessionId, id: GoalId) -> GoalView {
    let ServerResult::Goal(Some(view)) = ask(
        client,
        ClientAction::GetGoal {
            session_id,
            goal_id: Some(id),
        },
    )
    .await
    else {
        panic!("expected goal view");
    };
    *view
}

async fn goal_at(
    client: &mut Client,
    session: SessionId,
    goal: GoalId,
    status: GoalStatusKind,
) -> GoalView {
    bounded(async {
        loop {
            let current = goal_view(client, session, goal).await;
            if current.record.checkpoint.status == status
                && current.record.checkpoint.attempt.is_none()
            {
                break current;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

#[tokio::test]
async fn steering_wakes_a_goal_waiting_for_a_child() {
    steer_waiting_goal(ParentWait::Child).await;
}

#[tokio::test]
async fn steering_preserves_a_required_child_wait_without_a_wait_tool() {
    steer_waiting_goal(ParentWait::Completion).await;
}

#[tokio::test]
async fn steering_wakes_a_goal_waiting_for_an_answer() {
    steer_waiting_goal(ParentWait::Answer).await;
}

enum ParentWait {
    Child,
    Answer,
    Completion,
}

/// Keep the child's request open until a reconnected client has steered
/// the waiting parent and received a response. Neither side has a shell
/// job or a timer. The child still owes its result after the exchange.
async fn steer_waiting_goal(wait: ParentWait) {
    let answer = matches!(wait, ParentWait::Answer);
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let call = if answer {
        let child = finished_child(&mut client, &listener, root.id).await;
        let follow = json!({"agent_id": child.id, "question": QUESTION});
        silent_tool("ask", "agent_follow_up", follow)
    } else {
        let spawn = json!({"workspace": "research", "objective": "Find the fixture value."});
        silent_tool("spawn", "agent_spawn", spawn)
    };
    let goal = create_goal(&mut client, root.id).await;
    let (mut parent, _) = request(&listener).await;
    let run = active_run(&mut client, root.id).await;
    reply(&mut parent, &call).await;
    let ((mut parent, _), (mut child, _)) = parent_and_child(&listener).await;
    let id = list(&mut client, root.id).await[0].id;
    if answer {
        let question = newest_mail(&mut client, id).await.item.mail.id;
        wait_for_answer(&mut parent, question).await;
    } else if matches!(wait, ParentWait::Completion) {
        say(&mut parent, &goals::completion("Finished early", &[])).await;
    } else {
        wait_for_child(&mut parent, id, "wait").await;
    }
    let first = goal_at(&mut client, root.id, goal, GoalStatusKind::Waiting).await;
    let reason = if answer { "AgentAnswer" } else { "Child" };
    assert!(first.reason.as_deref().unwrap().starts_with(reason));
    assert_eq!(first.record.checkpoint.wake_at, None);
    drop(client);

    let mut client = Client::connect(&fixture.paths).await.unwrap();
    let later = "Please include a brief example.";
    let now = "What is the remaining work?";
    jobs::queue_message(
        &mut client,
        &run,
        Some(goal),
        QueuedInputKind::FollowUp,
        later,
    )
    .await;
    quiet(&listener).await;
    jobs::queue_message(
        &mut client,
        &run,
        Some(goal),
        QueuedInputKind::Steering,
        now,
    )
    .await;
    drop(client);
    let (mut parent, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert_eq!(text(&body).matches(now).count(), 1);
    assert!(!text(&body).contains(later));
    say(&mut parent, "I'm waiting for the fixture value.").await;
    let (mut parent, body) = request(&listener).await;
    assert_eq!(text(&body).matches(later).count(), 1);
    say(&mut parent, "I'll include an example.").await;

    let mut client = Client::connect(&fixture.paths).await.unwrap();
    let waiting = goal_at(&mut client, root.id, goal, GoalStatusKind::Waiting).await;
    assert_eq!(waiting.reason, first.reason);
    assert_eq!(waiting.record.checkpoint.wake_at, None);
    assert_eq!(waiting.work_items[0].consecutive_unchanged, 0);
    quiet(&listener).await;
    say(&mut child, if answer { ANSWER } else { RESULT }).await;
    let (mut parent, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert_eq!(text(&body).matches(now).count(), 1);
    assert_eq!(text(&body).matches(later).count(), 1);
    if answer {
        assert_model_mail(&body, ANSWER, AgentMailOrigin::Agent);
    }
    assert_eq!(
        child_at(&mut client, id, AgentState::Complete)
            .await
            .result
            .unwrap()
            .summary,
        RESULT
    );
    say(&mut parent, &goals::completion(RESULT, &[])).await;
    goal_at(&mut client, root.id, goal, GoalStatusKind::Complete).await;
    assert_no_unknown_effects(&mut client, &[root.id, id]).await;
    quiet(&listener).await;
    daemon.stop().await;
}

/// The goal yields its only slot to a finished child. When the child
/// spends its request allowance without answering, a reminder gives it
/// another turn. Only the child's reply should wake the goal.
#[tokio::test]
async fn a_goal_waiting_for_an_answer_reminds_the_child_and_reads_one_reply() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let mut config = s6_config(&endpoint, (1, 1));
    config.mail_limits.spacing_ms = 0;
    config.mail_limits.reminder_ms = 100;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    let goal = create_goal(&mut client, root.id).await;
    let (mut call, _) = request(&listener).await;
    let follow = json!({"agent_id": child.id, "question": QUESTION});
    reply(&mut call, &silent_tool("ask", "agent_follow_up", follow)).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let question = newest_mail(&mut client, child.id).await.item.mail.id;
    wait_for_answer(&mut call, question).await;

    // A prose response would answer the question. Spend the entire
    // allowance on read-only tools and leave the question unanswered.
    let (mut call, mut body) = request(&listener).await;
    assert!(from_child(&body));
    assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
    let first = active_run(&mut client, child.id).await;
    let waiting = goal_at(&mut client, root.id, goal, GoalStatusKind::Waiting).await;
    assert_eq!(waiting.work_items[0].consecutive_unchanged, 0);
    for index in 0..AnswerRun::REQUEST_LIMIT {
        reply(
            &mut call,
            &silent_tool(&format!("list-{index}"), "agent_list", json!({})),
        )
        .await;
        (call, body) = request(&listener).await;
        assert!(from_child(&body));
    }
    assert_ne!(active_run(&mut client, child.id).await.id, first.id);
    let reminder = newest_mail(&mut client, child.id).await;
    assert!(matches!(
        reminder.context.unwrap().event,
        Some(MailEvent::Reminder { question: id, notice: 1, .. }) if id == question
    ));
    let id = question.to_string();
    let short = &id[id.len() - 8..];
    assert!(
        reminder
            .item
            .mail
            .body
            .contains(&format!("question {short}."))
    );
    assert!(text(&body).contains(&format!("question {short}.")));
    assert!(text(&body).contains(&id));
    say(&mut call, ANSWER).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert_captured(&mut client, (root.id, child.id), question).await;
    assert_model_mail(&body, ANSWER, AgentMailOrigin::Agent);
    say(&mut call, &goals::completion(RESULT, &[])).await;
    goal_at(&mut client, root.id, goal, GoalStatusKind::Complete).await;
    assert_eq!(agent(&mut client, child.id).await.result, child.result);
    assert_no_unknown_effects(&mut client, &[root.id, child.id]).await;
    daemon.stop().await;
}

/// A child's answer resolves the wait, but the parent still owes the
/// provider its delay. Both the answer and the deadline survive a restart.
#[tokio::test]
async fn a_child_answer_during_retry_after_wakes_the_goal_once_after_restart() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let mut config = s6_config(&endpoint, (1, 1));
    config.retry = retry::QUICK;
    config.mail_limits.spacing_ms = 0;
    let (daemon, mut client) = fixture.start_config(Some(config.clone())).await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    let goal = create_goal(&mut client, root.id).await;
    let (mut call, _) = request(&listener).await;
    let follow = json!({"agent_id": child.id, "question": QUESTION});
    reply(&mut call, &silent_tool("ask", "agent_follow_up", follow)).await;
    let (mut call, _) = request(&listener).await;
    let question = newest_mail(&mut client, child.id).await.item.mail.id;

    // This update continues the parent at the wait boundary. Its next
    // request fails while the registered answer wait is still open.
    user_mail(&mut client, (child.id, root.id), MailKind::Update, NEWS).await;
    wait_for_answer(&mut call, question).await;
    let (mut call, body) = request(&listener).await;
    assert_model_mail(&body, NEWS, AgentMailOrigin::User);
    let run = active_run(&mut client, root.id).await;
    let earliest = quip_runtime::now_ms() + 5_000;
    goals::retry_after(&mut call, 5).await;

    let (mut call, body) = request(&listener).await;
    assert!(from_child(&body));
    assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
    let waiting = goal_at(&mut client, root.id, goal, GoalStatusKind::Waiting).await;
    assert_eq!(waiting.record.checkpoint.wake_at, None);
    assert_eq!(waiting.work_items[0].consecutive_unchanged, 0);
    let deadline = waiting.work_items[0].eligible_at.unwrap();
    assert!(deadline >= earliest);
    say(&mut call, ANSWER).await;
    bounded(async {
        loop {
            let view = goal_view(&mut client, root.id, goal).await;
            assert!(view.record.checkpoint.attempt.is_none());
            if let Some(wake) = view.record.checkpoint.wake_at {
                assert_eq!(wake, deadline);
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let pending = mailbox(&mut client, root.id).await;
    assert_eq!(pending.consumed + 1, pending.accepted);
    // Steering remains queued beside the answer through the same delay.
    let guidance = "Report the units as well.";
    jobs::queue_message(
        &mut client,
        &run,
        Some(goal),
        QueuedInputKind::Steering,
        guidance,
    )
    .await;
    drop(client);
    daemon.stop().await;

    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert_eq!(text(&body).matches(guidance).count(), 1);
    assert_captured(&mut client, (root.id, child.id), question).await;
    assert_model_mail(&body, ANSWER, AgentMailOrigin::Agent);
    // Check the daemon's staging time even if the test read the request late.
    let nodes = history(&mut client, root.active_branch).await;
    let staged = nodes.iter().find(|node| {
        matches!(
            &node.payload,
            NodePayload::AgentMail { items, .. }
                if items.iter().any(|item| item.item.mail.reply_to == Some(question))
        )
    });
    assert!(staged.expect("the staged answer").created_at >= deadline);
    say(&mut call, &goals::completion(RESULT, &[])).await;
    goal_at(&mut client, root.id, goal, GoalStatusKind::Complete).await;
    let cursor = mailbox(&mut client, root.id).await;
    assert_eq!(cursor.read, pending.accepted);
    assert_eq!(cursor.read, cursor.accepted);
    quiet(&listener).await;
    daemon.stop().await;
}

/// R15: mail to a root whose goal the user paused waits for the user.
#[tokio::test]
async fn user_paused_goal_holds_mail() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    let goal = create_goal(&mut client, root.id).await;
    let (_call, _) = request(&listener).await;
    let lease = goal_view(&mut client, root.id, goal)
        .await
        .record
        .checkpoint
        .attempt
        .unwrap()
        .lease;
    ask(
        &mut client,
        ClientAction::CancelTurn(Box::new(CommandRequest::new(Command::RequestRunPause {
            lease,
        }))),
    )
    .await;
    let paused = goal_at(&mut client, root.id, goal, GoalStatusKind::Paused).await;

    let held = user_mail(
        &mut client,
        (child.id, root.id),
        MailKind::Question,
        QUESTION,
    )
    .await;
    let delivery = held.delivery.unwrap();
    assert_eq!(
        delivery.decision,
        DeliveryDecision::Held {
            reason: HoldReason::UserPaused
        }
    );
    quiet(&listener).await;
    assert_eq!(goal_view(&mut client, root.id, goal).await, paused);
    daemon.stop().await;
}

/// R15: mail to a goal waiting out a backoff reaches the attempt that
/// starts when the backoff ends, and that mail attempt is not charged.
#[tokio::test]
async fn goal_backoff_delivers_mail_when_it_ends() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    let goal = create_goal(&mut client, root.id).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, "Still reviewing.").await;
    let waiting = goal_at(&mut client, root.id, goal, GoalStatusKind::Waiting).await;
    assert_eq!(waiting.work_items[0].consecutive_unchanged, 1);

    user_mail(&mut client, (child.id, root.id), MailKind::Update, NEWS).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert_model_mail(&body, NEWS, AgentMailOrigin::User);
    say(&mut call, "Still reviewing.").await;
    // The mail attempt is not charged, so the next attempt starts at once and
    // is the second one charged.
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    say(&mut call, "Still reviewing.").await;
    let waiting = goal_at(&mut client, root.id, goal, GoalStatusKind::Waiting).await;
    assert_eq!(waiting.work_items[0].consecutive_unchanged, 2);
    daemon.stop().await;
}

/// R15: a goal blocked other than by an unknown effect gets one answer run
/// for a question; the goal stays blocked and its no-progress count stays.
#[tokio::test]
async fn blocked_goal_gets_an_answer_run_and_reevaluates() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    let goal = create_goal(&mut client, root.id).await;
    for _ in 0..3 {
        let (mut call, _) = request(&listener).await;
        say(&mut call, "Still reviewing.").await;
    }
    let blocked = goal_at(&mut client, root.id, goal, GoalStatusKind::Blocked).await;
    assert_eq!(blocked.work_items[0].consecutive_unchanged, 3);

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
        delivery
            .text
            .contains("Your parent will answer in one turn."),
        "{}",
        delivery.text
    );
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert_model_mail(&body, QUESTION, AgentMailOrigin::User);
    assert!(
        text(&body).contains("Your goal is blocked"),
        "{}",
        text(&body)
    );
    say(&mut call, "The value is 42.").await;
    settle_root(&mut client, &listener, root.id).await;
    let after = goal_at(&mut client, root.id, goal, GoalStatusKind::Blocked).await;
    assert_eq!(after.work_items[0].consecutive_unchanged, 3);
    assert_eq!(after.reason, blocked.reason);
    let cursor = mailbox(&mut client, root.id).await;
    assert_eq!(cursor.consumed, cursor.accepted);
    daemon.stop().await;
}

#[tokio::test]
async fn a_cancelled_goals_successor_waits_for_the_roots_mail_answer() {
    successor_after_answer(false).await;
}

#[tokio::test]
async fn cancelling_a_goal_during_a_borrowed_answer_releases_its_stopped_run() {
    successor_after_answer(true).await;
}

async fn successor_after_answer(borrow: bool) {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    let goal = create_goal(&mut client, root.id).await;
    for _ in 0..3 {
        let (mut call, _) = request(&listener).await;
        if borrow {
            reply(
                &mut call,
                &(delta(json!({"content":"partial"}), json!("length")) + "data: [DONE]\n\n"),
            )
            .await;
        } else {
            say(&mut call, "Still reviewing.").await;
        }
    }
    let blocked = goal_at(&mut client, root.id, goal, GoalStatusKind::Blocked).await;
    let stopped = if borrow {
        let run = active_run(&mut client, root.id).await;
        assert_eq!(run.state, RunState::Blocked);
        Some(run.id)
    } else {
        None
    };
    user_mail(
        &mut client,
        (child.id, root.id),
        MailKind::Question,
        QUESTION,
    )
    .await;
    let (mut call, body) = request(&listener).await;
    assert_model_mail(&body, QUESTION, AgentMailOrigin::User);
    if let Some(id) = stopped {
        assert_eq!(active_run(&mut client, root.id).await.id, id);
    }
    let next = GoalRequest {
        id: CommandId::new(),
        session_id: root.id,
        command: GoalUserCommand::Queue {
            spec: GoalSpec {
                objective: "Check the second fixture.".into(),
                criteria: vec![],
            },
        },
    };
    let next_id = GoalId(next.id.0);
    goals::submit(&mut client, &next).await;
    goals::submit(
        &mut client,
        &GoalRequest {
            id: CommandId::new(),
            session_id: root.id,
            command: GoalUserCommand::Cancel {
                target: GoalTarget {
                    id: goal,
                    revision: blocked.record.revision,
                },
            },
        },
    )
    .await;
    assert_eq!(
        goal_view(&mut client, root.id, next_id).await.record.slot,
        GoalSlot::Queued
    );
    say(&mut call, "The value is 42.").await;
    if let Some(id) = stopped {
        bounded(async {
            while get_run(&mut client, id).await.state != RunState::Cancelled {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
    }
    let (_call, body) = request(&listener).await;
    assert!(
        text(&body).contains("Check the second fixture."),
        "{}",
        text(&body)
    );
    assert_eq!(
        goal_view(&mut client, root.id, next_id).await.record.slot,
        GoalSlot::Active
    );
    daemon.stop().await;
}

/// Escape on the answer run of a root whose goal is blocked ends that run:
/// no stray paused run is left, the goal stays blocked, and the next
/// question gets its own answer run.
#[tokio::test]
async fn esc_on_a_blocked_goals_answer_run_ends_it() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    let goal = create_goal(&mut client, root.id).await;
    for _ in 0..3 {
        let (mut call, _) = request(&listener).await;
        say(&mut call, "Still reviewing.").await;
    }
    let blocked = goal_at(&mut client, root.id, goal, GoalStatusKind::Blocked).await;

    user_mail(
        &mut client,
        (child.id, root.id),
        MailKind::Question,
        QUESTION,
    )
    .await;
    let (_call, body) = request(&listener).await;
    assert!(
        text(&body).contains("Your goal is blocked"),
        "{}",
        text(&body)
    );
    let answering = active_run(&mut client, root.id).await;
    pause_run(&mut client, &answering).await;
    // The executor pauses the run, and the controller then ends it.
    bounded(async {
        while get_run(&mut client, answering.id).await.state != RunState::Completed {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    bounded(async {
        while !matches!(
            ask(
                &mut client,
                ClientAction::GetActiveRun {
                    session_id: root.id
                }
            )
            .await,
            ServerResult::ActiveRun(None)
        ) {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    quiet(&listener).await;
    let after = goal_at(&mut client, root.id, goal, GoalStatusKind::Blocked).await;
    assert_eq!(after.reason, blocked.reason);

    user_mail(
        &mut client,
        (child.id, root.id),
        MailKind::Question,
        "And the other fixture?",
    )
    .await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert!(
        text(&body).contains("Your goal is blocked"),
        "{}",
        text(&body)
    );
    say(&mut call, "The other value is 7.").await;
    settle_root(&mut client, &listener, root.id).await;
    goal_at(&mut client, root.id, goal, GoalStatusKind::Blocked).await;
    daemon.stop().await;
}

/// Wait until the run's request is queued for the engine or a slot.
async fn waiting_for_model(client: &mut Client, run_id: RunId) {
    bounded(async {
        loop {
            let ServerResult::TurnPreview(preview) = ask(
                client,
                ClientAction::GetTurnPreview {
                    run_id,
                    after: None,
                },
            )
            .await
            else {
                panic!("expected a preview");
            };
            if preview.is_some_and(|preview| preview.phase == TurnPhase::WaitingForModel) {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

/// The child's next request is its answer run: it carries the question and
/// the framing for a child the user paused. The child answers, its run
/// returns to paused, and it reads everything it was sent.
async fn answers_while_user_paused(
    client: &mut Client,
    listener: &TcpListener,
    child: AgentId,
    stopped: RunId,
) {
    let (mut call, body) = next_child_request(listener).await;
    assert_model_mail(&body, QUESTION, AgentMailOrigin::User);
    assert!(
        text(&body).contains("You are paused by the user. Quip woke you for one turn"),
        "{}",
        text(&body)
    );
    say(&mut call, "The value is 42.").await;
    let returned = stopped_run(client, child).await;
    assert_eq!((returned.id, returned.state), (stopped, RunState::Paused));
    assert_eq!(
        child_at(client, child, AgentState::Paused)
            .await
            .paused_by(),
        Some(PauseCause::User)
    );
    let cursor = bounded(async {
        loop {
            let cursor = mailbox(client, child).await;
            if cursor.read == cursor.accepted {
                break cursor;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(cursor.consumed, cursor.accepted);
}

/// U3: a question the child's turn staged just before the user's stop cut
/// its request still gets an answer run, under the shipped limits and with
/// one active run.
#[tokio::test]
async fn question_staged_before_a_stop_gets_an_answer_run() {
    for configuration in [(64, 1), (1, 1)] {
        let fixture = Fixture::new();
        let (listener, endpoint) = listener().await;
        let (daemon, mut client) = fixture
            .start_config(Some(s6_config(&endpoint, configuration)))
            .await;
        let root = fixture.session(&mut client).await;
        let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
        let (mut call, body) = request(&listener).await;
        assert!(from_child(&body));
        user_mail(
            &mut client,
            (root.id, child.id),
            MailKind::Question,
            QUESTION,
        )
        .await;
        reply(&mut call, &silent_tool("look", "ls", json!({}))).await;
        // The child's next request stages the question; the user stops it.
        let (_call, body) = request(&listener).await;
        assert!(from_child(&body));
        assert_model_mail(&body, QUESTION, AgentMailOrigin::User);
        user_pause_with(&mut client, root.id, child.id, true).await;
        let stopped = stopped_run(&mut client, child.id).await;
        assert_eq!(stopped.state, RunState::Paused, "{configuration:?}");
        let cursor = mailbox(&mut client, child.id).await;
        assert_eq!((cursor.consumed, cursor.read), (1, 0), "{configuration:?}");

        answers_while_user_paused(&mut client, &listener, child.id, stopped.id).await;
        settle_root(&mut client, &listener, root.id).await;
        quiet(&listener).await;
        daemon.stop().await;
    }
}

/// U3 under the shipped single inference slot: a pause that reaches a child
/// while its request waits for the slot stops it there, before it stages
/// its mail, and the paused child then answers in one turn.
#[tokio::test]
async fn pause_while_queued_for_the_slot_stages_nothing_and_the_child_answers() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(s6_config(&endpoint, (64, 1))))
        .await;
    let root = fixture.session(&mut client).await;
    // The root's request holds the only slot.
    start_turn(&mut client, &root).await;
    let (mut root_call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let child_run = bounded(async {
        loop {
            if let ServerResult::ActiveRun(Some(run)) = ask(
                &mut client,
                ClientAction::GetActiveRun {
                    session_id: child.id,
                },
            )
            .await
            {
                break run;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    waiting_for_model(&mut client, child_run.id).await;
    user_mail(
        &mut client,
        (root.id, child.id),
        MailKind::Question,
        QUESTION,
    )
    .await;
    user_pause(&mut client, root.id, child.id).await;
    // The child stops while the root still holds the slot, with its mail
    // unread and unstaged, and its answer run takes the child's place in the
    // queue.
    bounded(async {
        while get_run(&mut client, child_run.id).await.epoch < child_run.epoch + 2 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let cursor = mailbox(&mut client, child.id).await;
    assert_eq!((cursor.accepted, cursor.consumed), (1, 0));

    // The root's run reads the child's pause, in this run or the next.
    say(&mut root_call, "Noted.").await;
    answers_while_user_paused(&mut client, &listener, child.id, child_run.id).await;
    settle_root(&mut client, &listener, root.id).await;
    quiet(&listener).await;
    daemon.stop().await;
}

/// An answer run whose provider request fails leaves its question unread
/// and the child unable to take a turn; the user's wake starts one that
/// answers it.
#[tokio::test]
async fn wake_after_a_failed_answer_run_answers_the_staged_question() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(s6_config(&endpoint, (64, 1))))
        .await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (_child_call, _) = request(&listener).await;
    user_pause(&mut client, root.id, child.id).await;
    child_at(&mut client, child.id, AgentState::Paused).await;
    let stopped = stopped_run(&mut client, child.id).await;
    settle_root(&mut client, &listener, root.id).await;

    user_mail(
        &mut client,
        (root.id, child.id),
        MailKind::Question,
        QUESTION,
    )
    .await;
    let (mut call, body) = next_child_request(&listener).await;
    assert_model_mail(&body, QUESTION, AgentMailOrigin::User);
    let refusal = r#"{"error":{"message":"the fixture refuses this request"}}"#;
    let response = format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{refusal}",
        refusal.len()
    );
    call.write_all(response.as_bytes()).await.unwrap();
    call.shutdown().await.unwrap();
    // The executor blocks the run, and the controller then returns it to
    // the pause it resumed.
    bounded(async {
        while get_run(&mut client, stopped.id).await.state != RunState::Paused {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let cursor = mailbox(&mut client, child.id).await;
    assert_eq!((cursor.consumed, cursor.read), (1, 0));
    quiet(&listener).await;

    let paused = agent(&mut client, child.id).await;
    control(
        &mut client,
        &AgentControlRequest {
            id: CommandId::new(),
            session_id: root.id,
            command: AgentUserCommand::Wake { agent_id: child.id },
        },
    )
    .await;
    assert_eq!(paused.paused_by(), Some(PauseCause::User));
    answers_while_user_paused(&mut client, &listener, child.id, stopped.id).await;
    quiet(&listener).await;
    daemon.stop().await;
}

/// The root's newest message is the child's prose, captured as the answer to
/// `question`; it was sent once.
async fn assert_captured(
    client: &mut Client,
    (root, child): (SessionId, AgentId),
    question: MailId,
) {
    let answer = newest_mail(client, root).await;
    assert_eq!(
        (
            answer.item.mail.kind,
            answer.item.mail.from,
            answer.item.mail.reply_to
        ),
        (MailKind::Answer, child, Some(question))
    );
    assert_eq!(answer.item.mail.body, ANSWER);
    assert!(answer.context.unwrap().captured);
    let answers = inbox(client, root)
        .await
        .into_iter()
        .filter(|item| item.item.mail.kind == MailKind::Answer)
        .count();
    assert_eq!(answers, 1);
}

/// The root asks the stopped `child` and waits for the answer; the child's
/// answer run reads the question and answers in prose. The root wakes for
/// that prose, sent as its answer, and the child's run returns to the pause.
async fn root_asks_and_child_answers_in_prose(
    client: &mut Client,
    listener: &TcpListener,
    (root, child): (&Session, AgentId),
    stopped: &Run,
) {
    let root_run = start_turn(client, root).await;
    let (mut call, body) = request(listener).await;
    assert!(!from_child(&body));
    let ask = json!({"recipient": child, "kind": "question", "body": QUESTION});
    reply(&mut call, &tool("ask", "agent_send", ask)).await;
    let ((mut root_call, _), (mut child_call, child_body)) = parent_and_child(listener).await;
    assert_model_mail(&child_body, QUESTION, AgentMailOrigin::Agent);
    assert!(
        text(&child_body).contains("Quip woke you for one turn"),
        "{}",
        text(&child_body)
    );
    let question = newest_mail(client, child).await.item.mail.id;
    wait_for_answer(&mut root_call, question).await;
    assert_eq!(
        finished_run(client, root_run.id).await.state,
        RunState::Completed
    );
    say(&mut child_call, ANSWER).await;
    let (call, body) = request(listener).await;
    assert!(!from_child(&body), "the captured answer wakes the root");
    assert_captured(client, (root.id, child), question).await;
    let run = active_run(client, root.id).await;
    acknowledge(client, call, &run).await;
    let returned = stopped_run(client, child).await;
    assert_eq!(
        (returned.id, returned.state),
        (stopped.id, RunState::Paused)
    );
    quiet(listener).await;
}

/// A child its parent interrupted mid-request answers a question in prose
/// in the answer run the question started. The answer run resumed the
/// paused run, and its end restores that run's final response; the prose is
/// still sent as the answer the parent waits for.
#[tokio::test]
async fn parent_interrupted_child_answers_in_prose() {
    parent_interrupted_child_prose(false).await;
}

/// The same after the child sent its parent an update during its work: that
/// update came before the answer run and does not count as its reply.
#[tokio::test]
async fn parent_interrupted_child_answers_in_prose_after_an_update() {
    parent_interrupted_child_prose(true).await;
}

async fn parent_interrupted_child_prose(update: bool) {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (mut child_call, body) = request(&listener).await;
    assert!(from_child(&body));
    if update {
        let starting = json!({"recipient": root.id, "kind": "update", "body": "Starting on it."});
        reply(&mut child_call, &send_call("update", starting)).await;
        let ((root_call, _), (next, _)) = parent_and_child(&listener).await;
        child_call = next;
        let run = active_run(&mut client, root.id).await;
        acknowledge(&mut client, root_call, &run).await;
    }
    let root_run = start_turn(&mut client, &root).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let interrupt = json!({"agent_id": child.id, "mode": "pause"});
    reply(&mut call, &tool("interrupt", "agent_interrupt", interrupt)).await;
    let (mut call, _) = request(&listener).await;
    let paused = child_at(&mut client, child.id, AgentState::Paused).await;
    assert_eq!(paused.paused_by(), Some(PauseCause::Parent));
    let stopped = stopped_run(&mut client, child.id).await;
    assert_eq!(stopped.state, RunState::Paused);
    drop(child_call);
    say(&mut call, "Interrupted it.").await;
    assert_eq!(
        finished_run(&mut client, root_run.id).await.state,
        RunState::Completed
    );

    root_asks_and_child_answers_in_prose(&mut client, &listener, (&root, child.id), &stopped).await;
    assert_eq!(
        child_at(&mut client, child.id, AgentState::Paused)
            .await
            .paused_by(),
        Some(PauseCause::Parent)
    );
    daemon.stop().await;
}

/// An explicit close stops an in-flight request. No new mail or follow-up
/// can reactivate the assignment.
#[tokio::test]
async fn parent_interrupt_close_stops_active_child_and_prevents_reopening() {
    close_active_child(true).await;
}

#[tokio::test]
async fn parent_stop_without_a_mode_closes_the_assignment_permanently() {
    close_active_child(false).await;
}

async fn close_active_child(explicit: bool) {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (child_call, body) = request(&listener).await;
    assert!(from_child(&body));
    let active = active_run(&mut client, child.id).await;
    let root_run = start_turn(&mut client, &root).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let mut close = json!({"agent_id":child.id, "reason":"No longer needed."});
    if explicit {
        close["mode"] = json!("close");
    }
    reply(&mut call, &tool("close", "agent_interrupt", close)).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let closed = child_at(&mut client, child.id, AgentState::Cancelled).await;
    assert_eq!(closed.reason.as_deref(), Some("No longer needed."));
    assert_eq!(closed.pause_cause, None);
    assert!(matches!(
        finished_run(&mut client, active.id).await.state,
        RunState::Cancelled | RunState::Paused
    ));
    drop(child_call);
    let follow = json!({"agent_id":child.id, "objective":"Try again."});
    reply(&mut call, &silent_tool("follow", "agent_follow_up", follow)).await;
    let (call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert!(text(&body).contains("was cancelled. Use agent_spawn for new work."));
    acknowledge(&mut client, call, &root_run).await;
    root_is_idle(&mut client, &listener, root.id).await;
    assert_eq!(
        agent(&mut client, child.id).await.state,
        AgentState::Cancelled
    );
    daemon.stop().await;
}

/// The reason a parent gives agent_interrupt stays on the child's pause
/// record, and the child reads it when it next answers mail. A reason
/// longer than an agent reason may be is refused, and nothing is paused.
#[tokio::test]
async fn parent_interrupt_reason_reaches_the_paused_child() {
    const WHY: &str = "Wait: the schema is changing.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (child_call, body) = request(&listener).await;
    assert!(from_child(&body));
    let root_run = start_turn(&mut client, &root).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let long = json!({"agent_id": child.id, "mode": "pause", "reason": "x".repeat(AGENT_REASON_BYTES + 1)});
    reply(&mut call, &tool("long", "agent_interrupt", long)).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    assert!(
        text(&body).contains(
            "Not paused: agent status reason is empty, too long, or contains NUL. Nothing was changed."
        ),
        "{}",
        text(&body)
    );
    assert_eq!(
        agent(&mut client, child.id).await.state,
        AgentState::Running
    );
    let interrupt = json!({"agent_id": child.id, "mode": "pause", "reason": WHY});
    reply(
        &mut call,
        &silent_tool("interrupt", "agent_interrupt", interrupt),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    let paused = child_at(&mut client, child.id, AgentState::Paused).await;
    assert_eq!(paused.paused_by(), Some(PauseCause::Parent));
    assert_eq!(paused.reason.as_deref(), Some(WHY));
    let stopped = stopped_run(&mut client, child.id).await;
    drop(child_call);

    // The parent asks; the child's answer run opens with the reason.
    let ask = json!({"recipient": child.id, "kind": "question", "body": QUESTION});
    reply(&mut call, &send_call("ask", ask)).await;
    let ((mut root_call, _), (mut child_call, child_body)) = parent_and_child(&listener).await;
    assert_model_mail(&child_body, QUESTION, AgentMailOrigin::Agent);
    let framing = text(&child_body);
    assert!(
        framing.contains(
            "You are paused by your parent. Quip woke you for one turn to read and answer the mail below. Your parent gave this reason for the pause (JSON string): "
        ) && framing.contains(WHY),
        "{framing}"
    );
    let question = newest_mail(&mut client, child.id).await.item.mail.id;
    wait_for_answer(&mut root_call, question).await;
    assert_eq!(
        finished_run(&mut client, root_run.id).await.state,
        RunState::Completed
    );
    say(&mut child_call, ANSWER).await;
    let (call, body) = request(&listener).await;
    assert!(!from_child(&body), "the captured answer wakes the root");
    assert_captured(&mut client, (root.id, child.id), question).await;
    let run = active_run(&mut client, root.id).await;
    acknowledge(&mut client, call, &run).await;
    let returned = stopped_run(&mut client, child.id).await;
    assert_eq!(
        (returned.id, returned.state),
        (stopped.id, RunState::Paused)
    );
    let still = child_at(&mut client, child.id, AgentState::Paused).await;
    assert_eq!(
        (still.paused_by(), still.reason.as_deref()),
        (Some(PauseCause::Parent), Some(WHY))
    );
    quiet(&listener).await;
    daemon.stop().await;
}

/// A child the user paused with Esc answers its parent's question in prose
/// in one turn; the prose is the answer the parent waits for.
#[tokio::test]
async fn user_paused_child_answers_in_prose() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (_child_call, _) = request(&listener).await;
    user_pause_with(&mut client, root.id, child.id, true).await;
    child_at(&mut client, child.id, AgentState::Paused).await;
    let stopped = stopped_run(&mut client, child.id).await;
    settle_root(&mut client, &listener, root.id).await;

    root_asks_and_child_answers_in_prose(&mut client, &listener, (&root, child.id), &stopped).await;
    assert_eq!(
        child_at(&mut client, child.id, AgentState::Paused)
            .await
            .paused_by(),
        Some(PauseCause::User)
    );
    daemon.stop().await;
}

/// A question the child's turn staged just before the user's stop is
/// answered by the answer run that follows, which reads it in its context
/// rather than as new mail. Its prose is still the answer.
#[tokio::test]
async fn prose_answer_to_a_question_staged_before_the_stop_is_captured() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture
        .start_config(Some(concurrent_config(&endpoint)))
        .await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (mut child_call, _) = request(&listener).await;
    let root_run = start_turn(&mut client, &root).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let ask = json!({"recipient": child.id, "kind": "question", "body": QUESTION});
    reply(&mut call, &tool("ask", "agent_send", ask)).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let question = newest_mail(&mut client, child.id).await.item.mail.id;
    wait_for_answer(&mut call, question).await;
    assert_eq!(
        finished_run(&mut client, root_run.id).await.state,
        RunState::Completed
    );
    // The child's next request stages the question; the user stops it.
    reply(&mut child_call, &silent_tool("look", "ls", json!({}))).await;
    let (_call, body) = request(&listener).await;
    assert!(from_child(&body));
    assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
    user_pause_with(&mut client, root.id, child.id, true).await;
    let stopped = stopped_run(&mut client, child.id).await;
    assert_eq!(stopped.state, RunState::Paused);
    let cursor = mailbox(&mut client, child.id).await;
    assert_eq!((cursor.consumed, cursor.read), (1, 0));

    // The root reads the pause while the child answers in one turn.
    let ((mut root_call, _), (mut child_call, body)) = parent_and_child(&listener).await;
    assert_model_mail(&body, QUESTION, AgentMailOrigin::Agent);
    let run = active_run(&mut client, root.id).await;
    say(&mut root_call, "Noted.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    say(&mut child_call, ANSWER).await;
    let (call, body) = request(&listener).await;
    assert!(!from_child(&body), "the captured answer wakes the root");
    assert_captured(&mut client, (root.id, child.id), question).await;
    let run = active_run(&mut client, root.id).await;
    acknowledge(&mut client, call, &run).await;
    let returned = stopped_run(&mut client, child.id).await;
    assert_eq!(
        (returned.id, returned.state),
        (stopped.id, RunState::Paused)
    );
    quiet(&listener).await;
    daemon.stop().await;
}

/// A paused child whose answer run did not answer a question its parent
/// waits on is reminded like an idle one, and reads the reminder in another
/// one-turn answer run, where it answers. It stays paused throughout.
#[tokio::test]
async fn paused_child_is_reminded_in_an_answer_run() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let mut config = concurrent_config(&endpoint);
    config.mail_limits.reminder_ms = 200;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let root = fixture.session(&mut client).await;
    let child = spawn_research_child(&mut client, root.id, "Report the fixture value.").await;
    let (child_call, _) = request(&listener).await;
    let root_run = start_turn(&mut client, &root).await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let interrupt = json!({"agent_id": child.id, "mode": "pause"});
    reply(&mut call, &tool("interrupt", "agent_interrupt", interrupt)).await;
    let (mut call, _) = request(&listener).await;
    child_at(&mut client, child.id, AgentState::Paused).await;
    let stopped = stopped_run(&mut client, child.id).await;
    drop(child_call);
    let ask = json!({"recipient": child.id, "kind": "question", "body": QUESTION});
    reply(&mut call, &send_call("ask", ask)).await;
    let ((mut root_call, _), (mut child_call, _)) = parent_and_child(&listener).await;
    let question = newest_mail(&mut client, child.id).await.item.mail.id;
    wait_for_answer(&mut root_call, question).await;
    assert_eq!(
        finished_run(&mut client, root_run.id).await.state,
        RunState::Completed
    );

    // The answer run tells the parent something else and ends without an
    // answer; the root reads that and keeps waiting.
    let checking = json!({"recipient": root.id, "kind": "update", "body": "Checking."});
    reply(&mut child_call, &send_call("update", checking)).await;
    let (mut child_call, _) = next_child_request(&listener).await;
    say(&mut child_call, "I will look into it.").await;

    // The reminder starts another answer run, which answers.
    let (mut child_call, body) = next_child_request(&listener).await;
    let reminded = text(&body);
    assert!(
        reminded.contains("Reminder:") && reminded.contains(&question.to_string()),
        "{reminded}"
    );
    assert!(
        reminded.contains("You are paused by your parent. Quip woke you for one turn"),
        "{reminded}"
    );
    let answer = json!({"kind": "answer", "reply_to": question, "body": ANSWER});
    reply(&mut child_call, &send_call("answer", answer)).await;
    let ((root_call, root_body), (mut child_call, _)) = parent_and_child(&listener).await;
    assert_model_mail(&root_body, ANSWER, AgentMailOrigin::Agent);
    say(&mut child_call, "Answered.").await;
    let run = active_run(&mut client, root.id).await;
    acknowledge(&mut client, root_call, &run).await;
    let returned = stopped_run(&mut client, child.id).await;
    assert_eq!(
        (returned.id, returned.state),
        (stopped.id, RunState::Paused)
    );
    assert_eq!(
        child_at(&mut client, child.id, AgentState::Paused)
            .await
            .paused_by(),
        Some(PauseCause::Parent)
    );
    quiet(&listener).await;
    daemon.stop().await;
}
