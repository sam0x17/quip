//! External mail that expects a reply and that a one-turn answer run read
//! first (gent-host): mail the run staged, mail delivered while it ran, or
//! mail a full turn staged before the user stopped it. Such a run refuses
//! MCP tools, so it cannot reply through the service that delivered the
//! mail. The mail stays unread and its reply
//! owed; the chat's next full turn asks for that reply once, by message ID
//! and sender, with the body in its context, under the chat's own
//! permissions and saved tool selection. That turn may be a resume or a new
//! turn that replaces the paused one. Nothing starts a turn for it, and a
//! crash in between keeps that state. Mail that expects no reply is read in
//! the answer run as before.

use super::{
    answers::{finished_child, pause_run, resume_run, stopped_run},
    external_mail::{LABEL, accepted, deliver, inbox, letter},
    permissions_live::NO_SHELL,
    *,
};
use quip_runtime::{Settings, SettingsStore, settings::McpServerSettings};
use quip_test_support::{
    ledger::EffectLedger,
    mcp::{CallBehavior, StdioScript},
};

/// The Gent server's reply tool, as the model sees it.
const REPLY_TOOL: &str = "mcp__gent__reply";
const EXTERNAL: &str = "Please confirm the release date.";
/// What the hidden note that asks for an owed reply says of every message.
const OWED: &str = "was read in a one-turn run, which could not reply to it.";

/// A fake Gent server whose `reply` tool answers "Reply sent." and records
/// each call, tagged with the chat it serves, in `gent-calls`.
fn gent_server(fixture: &Fixture) -> McpServerSettings {
    let schema = json!({"type": "object", "properties": {
        "message_id": {"type": "string"}, "body": {"type": "string"}}});
    let (executable, args) = StdioScript::new("gent")
        .tool("reply", schema)
        .on_call("reply", CallBehavior::Text("Reply sent.".into()))
        .ledger(fixture.cwd.join("gent-calls"))
        .ledger_tag("QUIP_SESSION_ID")
        .command();
    McpServerSettings::Stdio {
        enabled: true,
        executable,
        args,
        cwd: fixture.cwd.clone(),
        inherit_environment: None,
        connection_scope: Default::default(),
    }
}

fn gent_calls(fixture: &Fixture) -> Vec<String> {
    EffectLedger::new(fixture.cwd.join("gent-calls")).entries()
}

/// Settings with the Gent server, root chats under `permissions`, and one
/// one-turn answer run for mail to a root the user paused; and the daemon
/// configuration that matches them.
fn configure(fixture: &Fixture, endpoint: &str, permissions: AgentPermissions) -> ExecutionConfig {
    let mut settings = Settings::default();
    settings.agents.permissions = permissions;
    settings.agents.mail.paused_root = PausedRootMail::OneTurn;
    settings
        .mcp
        .servers
        .insert("gent".into(), gent_server(fixture));
    SettingsStore::open(&fixture.paths.config)
        .unwrap()
        .initialize(settings)
        .unwrap();
    let mut config = concurrent_config(endpoint);
    config.agents.permissions = permissions;
    config.agents.mail.paused_root = PausedRootMail::OneTurn;
    config
}

/// The tool names a model request offers, none when it sends no tools.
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

/// The text of every message of a model request, unescaped.
fn contents(request: &Value) -> String {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| match &message["content"] {
            Value::String(text) => text.clone(),
            Value::Array(blocks) => blocks
                .iter()
                .map(|block| {
                    block["text"]
                        .as_str()
                        .map_or_else(|| block.to_string(), str::to_owned)
                })
                .collect::<Vec<_>>()
                .join("\n"),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The note that asks for the reply `letter` expects, as `request` shows it.
fn notes(request: &Value, letter: &ExternalMailRequest) -> usize {
    contents(request)
        .matches(&format!(
            "[Quip] External message {} from \"{LABEL}\" {OWED}",
            letter.message_id
        ))
        .count()
}

/// No model request arrives for a while: nothing starts a turn.
async fn quiet(listener: &TcpListener) {
    assert!(
        timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err(),
        "no turn may start"
    );
}

/// Stops the daemon as `kill -9` would: its task ends where it is, with no
/// shutdown, and the next daemon finds the journal as the crash left it.
async fn crash(fixture: &Fixture, mut daemon: Daemon) {
    let task = daemon.task.take().unwrap();
    task.abort();
    let _ = task.await;
    drop(daemon);
    bounded(async {
        loop {
            if let Ok(guard) = quip_runtime::StateGuard::acquire(&fixture.paths) {
                drop(guard);
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

/// The chat's history nodes that ask for an owed reply.
async fn note_nodes(client: &mut Client, session: &Session) -> usize {
    history(client, session.active_branch)
        .await
        .into_iter()
        .filter(|node| {
            matches!(&node.payload, NodePayload::CustomMessage { kind, display: false, .. }
                if kind == quip_agent::executor::EXTERNAL_REPLY)
        })
        .count()
}

/// A root chat the user paused with one-turn answers on, after mail from
/// outside Quip and then a question from its finished child: the question
/// started a one-turn answer run, which read both and returned the turn to
/// its pause. With `saved` flags, the root saved that tool selection before
/// its paused turn began.
struct Answered {
    daemon: Daemon,
    client: Client,
    listener: TcpListener,
    config: ExecutionConfig,
    root: Session,
    /// The paused turn, after the answer run.
    run: Run,
    /// The paused turn's own model request, before the pause.
    prior: Value,
    letter: ExternalMailRequest,
    receipt: ExternalMailReceipt,
}

async fn answered(
    fixture: &Fixture,
    permissions: AgentPermissions,
    expects_reply: bool,
) -> Answered {
    answered_with(fixture, permissions, expects_reply, None).await
}

async fn answered_with(
    fixture: &Fixture,
    permissions: AgentPermissions,
    expects_reply: bool,
    saved: Option<ToolFlags>,
) -> Answered {
    let (listener, endpoint) = listener().await;
    let config = configure(fixture, &endpoint, permissions);
    let (daemon, mut client) = fixture.start_config(Some(config.clone())).await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    if let Some(flags) = saved {
        command(
            ask(
                &mut client,
                ClientAction::Execute(Box::new(CommandRequest::new(Command::SetChatTools {
                    session_id: root.id,
                    expected_revision: 0,
                    flags,
                }))),
            )
            .await,
        );
    }

    // The user's turn, paused while its model request is open.
    let run = start_turn(&mut client, &root).await;
    let (_call, prior) = request(&listener).await;
    assert!(!from_child(&prior));
    pause_run(&mut client, &run).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Paused
    );

    // The external mail starts no answer run: it waits for a full turn.
    let letter = letter(root.id, EXTERNAL, expects_reply);
    let receipt = accepted(deliver(&mut client, &letter).await);
    assert_eq!(receipt.disposition, ExternalDisposition::Held);
    assert_eq!(receipt.reason, Some(HoldReason::UserPaused));
    quiet(&listener).await;

    // Other mail starts one, which reads both and cannot use MCP tools.
    user_mail(
        &mut client,
        (child.id, root.id),
        MailKind::Question,
        QUESTION,
    )
    .await;
    let (mut call, body) = request(&listener).await;
    assert!(!from_child(&body));
    let read = contents(&body);
    assert!(
        read.contains("You are paused by the user. Quip woke you for one turn"),
        "{read}"
    );
    assert!(read.contains(QUESTION), "{read}");
    assert!(read.contains(EXTERNAL), "{read}");
    assert_eq!(
        read.contains(
            "This message expects a reply, which this one-turn run cannot send: it refuses the tools of the service that delivered it."
        ),
        expects_reply,
        "{read}"
    );
    assert_eq!(notes(&body, &letter), 0);
    say(&mut call, "The value is 42; I continue when resumed.").await;
    let returned = stopped_run(&mut client, root.id).await;
    assert_eq!((returned.id, returned.state), (run.id, RunState::Paused));
    Answered {
        daemon,
        client,
        listener,
        config,
        root,
        run: returned,
        prior,
        letter,
        receipt,
    }
}

/// The mail's current state, as a resend of it reports.
async fn state(client: &mut Client, letter: &ExternalMailRequest) -> MailState {
    let resent = accepted(deliver(client, letter).await);
    assert!(resent.duplicate, "{resent:?}");
    resent.state.expect("a resend reports the mail's state")
}

/// Asserts that the mail is read, its reply still owed: the answer run's
/// model answered after it, but a resend and the chat's unread mail show it
/// held for the user's resume, not read or answered.
async fn assert_owed(client: &mut Client, root: SessionId, letter: &ExternalMailRequest) {
    let held = MailState::Held {
        reason: HoldReason::UserPaused,
    };
    let mail = quip_store::external_mail_id(root, letter.message_id);
    assert_eq!(state(client, letter).await, held);
    let unread = inbox(client, root).await;
    let item = unread
        .iter()
        .find(|item| item.item.mail.id == mail)
        .unwrap_or_else(|| panic!("the owed mail is unread: {unread:?}"));
    assert_eq!(item.state, Some(held));
    let cursor = mailbox(client, root).await;
    assert!(cursor.read >= item.item.sequence, "{cursor:?}");
}

/// An answer run started by other mail reads external mail that expects a
/// reply without marking it read or answered. The user's resume is the
/// chat's next full turn: it asks for the reply by message ID and sender
/// label, holds the body as external data, offers the Gent tool the chat
/// already had and runs its call. It asks once.
#[tokio::test]
async fn an_answer_run_leaves_the_reply_owed_to_the_next_full_turn() {
    let fixture = Fixture::new();
    let mut answered = answered(&fixture, AgentPermissions::FULL, true).await;
    let client = &mut answered.client;
    let letter = answered.letter.clone();
    assert_owed(client, answered.root.id, &answered.letter).await;
    assert!(offered(&answered.prior).contains(&REPLY_TOOL.to_owned()));
    quiet(&answered.listener).await;
    assert_eq!(note_nodes(client, &answered.root).await, 0);

    resume_run(client, &answered.run).await;
    let (mut call, body) = request(&answered.listener).await;
    let text = contents(&body);
    assert_eq!(notes(&body, &letter), 1, "{text}");
    for expected in [
        format!(
            "This message expects a reply: reply now with the tools of the service that delivered it, giving message_id {}, if the user's instructions allow it.",
            letter.message_id
        ),
        "agent_send cannot reach this sender.".to_owned(),
        format!(
            "agent_mail_read {{\"mail\": [\"{}\"]}} shows it again.",
            answered.receipt.mail_id
        ),
        // The body, in the answer run's mail, wrapped as data from its sender.
        format!("source=\"external:{LABEL}\" ref=\"{}\">", letter.message_id),
        format!("   {EXTERNAL}"),
    ] {
        assert!(text.contains(&expected), "{expected}\n{text}");
    }
    // The note is Quip's, outside any data wrapper.
    let note = text.find(OWED).unwrap();
    assert!(!text[..note].ends_with("source=\"external"), "{text}");
    // The same tools as the chat's own turn before the pause: no more.
    assert_eq!(offered(&body), offered(&answered.prior));
    assert!(offered(&body).contains(&REPLY_TOOL.to_owned()));

    let arguments = json!({"message_id": letter.message_id, "body": "Friday."});
    reply(&mut call, &tool("gent-reply", REPLY_TOOL, arguments)).await;
    let (mut call, body) = request(&answered.listener).await;
    assert!(contents(&body).contains("Reply sent."), "{body}");
    say(&mut call, "Replied through Gent.").await;
    assert_eq!(
        finished_run(client, answered.run.id).await.state,
        RunState::Completed
    );
    assert_eq!(
        gent_calls(&fixture),
        vec![format!("reply {}", answered.root.id)]
    );
    assert_eq!(state(client, &letter).await, MailState::Read);
    assert!(
        inbox(client, answered.root.id)
            .await
            .iter()
            .all(|item| item.item.mail.id != answered.receipt.mail_id)
    );

    // A later turn is not asked again.
    let later = start_turn(client, &answered.root).await;
    let (mut call, body) = request(&answered.listener).await;
    assert_eq!(notes(&body, &letter), 1, "only the first note, in history");
    say(&mut call, "Nothing more.").await;
    finished_run(client, later.id).await;
    assert_eq!(note_nodes(client, &answered.root).await, 1);
    quiet(&answered.listener).await;
    answered.daemon.stop().await;
}

/// The full turn that is asked for the reply keeps the chat's permissions:
/// a root whose settings take away the shell is still restricted, so it is
/// offered no MCP tools, as before the answer run, and cannot reply.
#[tokio::test]
async fn the_owed_reply_grants_a_restricted_chat_nothing() {
    let fixture = Fixture::new();
    let mut answered = answered(&fixture, NO_SHELL, true).await;
    let client = &mut answered.client;
    assert_owed(client, answered.root.id, &answered.letter).await;
    let before = offered(&answered.prior);
    assert!(!before.contains(&REPLY_TOOL.to_owned()), "{before:?}");
    assert!(!before.iter().any(|name| name.starts_with("mcp__")));

    resume_run(client, &answered.run).await;
    let (mut call, body) = request(&answered.listener).await;
    assert_eq!(notes(&body, &answered.letter), 1, "{}", contents(&body));
    assert_eq!(offered(&body), before);
    assert!(
        contents(&body).contains("Agent permissions now:"),
        "still restricted"
    );
    say(&mut call, "I cannot reply from this chat.").await;
    assert_eq!(
        finished_run(client, answered.run.id).await.state,
        RunState::Completed
    );
    assert!(gent_calls(&fixture).is_empty());
    // It was asked once; the user decides what happens next.
    assert_eq!(state(client, &answered.letter).await, MailState::Read);
    quiet(&answered.listener).await;
    answered.daemon.stop().await;
}

/// The full turn that is asked for the reply keeps the tool selection the
/// chat saved: a chat saved with `--no-tools`, with `--tools read` or with
/// `--no-mcp` is offered what it was offered before the answer run, never
/// the Gent tool, and a call to that tool anyway is refused without
/// starting. It is asked once all the same.
#[tokio::test]
async fn the_owed_reply_keeps_the_chats_saved_tool_selection() {
    for (flag, saved) in [
        (
            "--no-tools",
            ToolFlags {
                no_tools: Some(NoTools::All),
                ..ToolFlags::default()
            },
        ),
        (
            "--tools read",
            ToolFlags {
                tools: Some(vec!["read".into()]),
                ..ToolFlags::default()
            },
        ),
        (
            "--no-mcp",
            ToolFlags {
                no_mcp: true,
                ..ToolFlags::default()
            },
        ),
    ] {
        let fixture = Fixture::new();
        let mut answered = answered_with(&fixture, AgentPermissions::FULL, true, Some(saved)).await;
        let client = &mut answered.client;
        assert_owed(client, answered.root.id, &answered.letter).await;
        let before = offered(&answered.prior);
        assert!(
            !before.iter().any(|name| name.starts_with("mcp__")),
            "{flag}: {before:?}"
        );

        resume_run(client, &answered.run).await;
        let (mut call, body) = request(&answered.listener).await;
        assert_eq!(
            notes(&body, &answered.letter),
            1,
            "{flag}: {}",
            contents(&body)
        );
        assert_eq!(offered(&body), before, "{flag}");
        let arguments = json!({"message_id": answered.letter.message_id, "body": "Friday."});
        reply(&mut call, &tool("gent-reply", REPLY_TOOL, arguments)).await;
        let (mut call, body) = request(&answered.listener).await;
        assert!(
            contents(&body).contains(&format!(
                "{REPLY_TOOL} is not in this chat's tool selection"
            )),
            "{flag}: {}",
            contents(&body)
        );
        say(&mut call, "I cannot reply from this chat.").await;
        assert_eq!(
            finished_run(client, answered.run.id).await.state,
            RunState::Completed,
            "{flag}"
        );
        let [call] = <[ToolInvocation; 1]>::try_from(
            invocations(client, answered.run.id)
                .await
                .into_iter()
                .filter(|call| call.name == REPLY_TOOL)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert!(call.outcome.unwrap().not_started(), "{flag}");
        assert!(gent_calls(&fixture).is_empty(), "{flag}");
        assert_eq!(state(client, &answered.letter).await, MailState::Read);
        assert_eq!(note_nodes(client, &answered.root).await, 1, "{flag}");
        quiet(&answered.listener).await;
        answered.daemon.stop().await;
    }
}

/// A user turn that starts in place of the paused one, as Escape and Enter
/// do (`BeginTurn.supersede`), retried while the paused turn's executor is
/// still finishing.
async fn supersede(client: &mut Client, root: &Session, paused: &Run, text: &str) -> Run {
    let ServerResult::Branch(branch) = ask(
        client,
        ClientAction::GetBranch {
            branch_id: root.active_branch,
        },
    )
    .await
    else {
        panic!("expected the branch");
    };
    let replace = CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: root.id,
        branch_id: root.active_branch,
        expected_revision: branch.context_revision,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, text),
        from_queue: None,
        supersede: Some(paused.lease()),
    });
    let accepted = bounded(async {
        loop {
            match client
                .request(ClientAction::StartTurn(Box::new(replace.clone())))
                .await
            {
                Ok(response) => break command(response),
                Err(RuntimeError::Remote(error))
                    if error.code == ErrorCode::Busy && error.message == EXECUTOR_FINISHING => {}
                Err(error) => panic!("the replacing turn was refused: {error}"),
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let replacing = receipt_run(&accepted);
    assert_ne!(replacing.id, paused.id);
    replacing
}

/// A new turn that replaces the paused one after the answer run is the
/// chat's next full turn: it is asked for the reply once, after the user's
/// new message, with the tools the paused turn had, and the replaced turn
/// ends cancelled. A later turn is not asked again.
#[tokio::test]
async fn a_new_turn_in_place_of_the_paused_one_is_asked_for_the_reply_once() {
    let fixture = Fixture::new();
    let mut answered = answered(&fixture, AgentPermissions::FULL, true).await;
    let client = &mut answered.client;
    let letter = answered.letter.clone();
    assert_owed(client, answered.root.id, &letter).await;
    quiet(&answered.listener).await;

    let replacing = supersede(client, &answered.root, &answered.run, "Start over.").await;
    let (mut call, body) = request(&answered.listener).await;
    let text = contents(&body);
    assert_eq!(notes(&body, &letter), 1, "{text}");
    assert!(
        text.find("Start over.").unwrap() < text.find(OWED).unwrap(),
        "the note follows the user's message: {text}"
    );
    assert_eq!(offered(&body), offered(&answered.prior));
    let arguments = json!({"message_id": letter.message_id, "body": "Friday."});
    reply(&mut call, &tool("gent-reply", REPLY_TOOL, arguments)).await;
    let (mut call, body) = request(&answered.listener).await;
    assert!(contents(&body).contains("Reply sent."), "{body}");
    say(&mut call, "Replied through Gent.").await;
    assert_eq!(
        finished_run(client, replacing.id).await.state,
        RunState::Completed
    );
    let replaced = get_run(client, answered.run.id).await;
    assert_eq!(replaced.state, RunState::Cancelled);
    assert_eq!(
        replaced.reason.as_deref(),
        Some(quip_store::SUPERSEDED_REASON)
    );
    assert_eq!(
        gent_calls(&fixture),
        vec![format!("reply {}", answered.root.id)]
    );
    assert_eq!(state(client, &letter).await, MailState::Read);
    assert_eq!(note_nodes(client, &answered.root).await, 1);

    let later = start_turn(client, &answered.root).await;
    let (mut call, body) = request(&answered.listener).await;
    assert_eq!(notes(&body, &letter), 1, "only the first note, in history");
    say(&mut call, "Nothing more.").await;
    finished_run(client, later.id).await;
    assert_eq!(note_nodes(client, &answered.root).await, 1);
    quiet(&answered.listener).await;
    answered.daemon.stop().await;
}

/// The user pauses the resumed turn that asked for the reply before its
/// model answers, then starts a new turn in its place. The note stays in
/// history, so the new turn's model reads it once, and no second note is
/// appended.
#[tokio::test]
async fn a_new_turn_in_place_of_the_asking_turn_keeps_its_one_note() {
    let fixture = Fixture::new();
    let mut answered = answered(&fixture, AgentPermissions::FULL, true).await;
    let client = &mut answered.client;
    let letter = answered.letter.clone();
    assert_owed(client, answered.root.id, &letter).await;

    resume_run(client, &answered.run).await;
    let (_call, body) = request(&answered.listener).await;
    assert_eq!(notes(&body, &letter), 1, "{}", contents(&body));
    let resumed = get_run(client, answered.run.id).await;
    pause_run(client, &resumed).await;
    let paused = finished_run(client, answered.run.id).await;
    assert_eq!(paused.state, RunState::Paused, "{:?}", paused.reason);
    assert_eq!(note_nodes(client, &answered.root).await, 1);

    let replacing = supersede(client, &answered.root, &paused, "Start over.").await;
    let (mut call, body) = request(&answered.listener).await;
    assert_eq!(notes(&body, &letter), 1, "{}", contents(&body));
    assert!(offered(&body).contains(&REPLY_TOOL.to_owned()));
    say(&mut call, "I will reply in a moment.").await;
    assert_eq!(
        finished_run(client, replacing.id).await.state,
        RunState::Completed
    );
    assert_eq!(note_nodes(client, &answered.root).await, 1);
    assert_eq!(state(client, &letter).await, MailState::Read);
    quiet(&answered.listener).await;
    answered.daemon.stop().await;
}

/// A crash between the answer run and the full turn keeps the reply owed:
/// after the restart the mail is still unread and starts nothing, and the
/// resume asks for it once. A crash while that turn's request is open
/// leaves the one note it appended, which the next resume reuses.
#[tokio::test]
async fn a_crash_keeps_the_reply_owed_exactly_once() {
    let fixture = Fixture::new();
    let mut answered = answered(&fixture, AgentPermissions::FULL, true).await;
    crash(&fixture, answered.daemon).await;
    let (daemon, client) = fixture.start_config(Some(answered.config.clone())).await;
    (answered.daemon, answered.client) = (daemon, client);
    quiet(&answered.listener).await;
    let mut client = Client::connect(&fixture.paths).await.unwrap();
    assert_owed(&mut client, answered.root.id, &answered.letter).await;
    let Answered {
        daemon,
        listener,
        config,
        root,
        run,
        letter,
        ..
    } = answered;
    let paused = get_run(&mut client, run.id).await;
    assert_eq!(paused.state, RunState::Paused);
    assert_eq!(note_nodes(&mut client, &root).await, 0);
    quiet(&listener).await;

    // The resume asks for the reply; the daemon dies with that request open.
    resume_run(&mut client, &paused).await;
    let (call, body) = request(&listener).await;
    assert_eq!(notes(&body, &letter), 1);
    drop(call);
    drop(client);
    crash(&fixture, daemon).await;

    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    assert_eq!(note_nodes(&mut client, &root).await, 1);
    // Asked once, so no longer owed.
    assert_eq!(state(&mut client, &letter).await, MailState::Read);
    // The turn the crash cut off waits for the user, who resumes it.
    let stopped = get_run(&mut client, run.id).await;
    assert_eq!(stopped.state, RunState::Interrupted);
    quiet(&listener).await;
    resume_run(&mut client, &stopped).await;
    let (mut call, body) = request(&listener).await;
    assert_eq!(notes(&body, &letter), 1, "{}", contents(&body));
    assert!(offered(&body).contains(&REPLY_TOOL.to_owned()));
    let arguments = json!({"message_id": letter.message_id, "body": "Friday."});
    reply(&mut call, &tool("gent-reply", REPLY_TOOL, arguments)).await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, "Replied through Gent.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(note_nodes(&mut client, &root).await, 1);
    assert_eq!(gent_calls(&fixture), vec![format!("reply {}", root.id)]);
    quiet(&listener).await;
    daemon.stop().await;
}

/// External mail that expects no reply is read in the answer run as any
/// mail is: it is read, and the next full turn is asked for nothing.
#[tokio::test]
async fn mail_that_expects_no_reply_is_read_in_the_answer_run() {
    let fixture = Fixture::new();
    let mut answered = answered(&fixture, AgentPermissions::FULL, false).await;
    let client = &mut answered.client;
    assert_eq!(state(client, &answered.letter).await, MailState::Read);
    assert!(
        inbox(client, answered.root.id)
            .await
            .iter()
            .all(|item| item.item.mail.id != answered.receipt.mail_id)
    );
    quiet(&answered.listener).await;

    resume_run(client, &answered.run).await;
    let (mut call, body) = request(&answered.listener).await;
    assert!(!contents(&body).contains(OWED), "{}", contents(&body));
    assert_eq!(offered(&body), offered(&answered.prior));
    say(&mut call, "Done.").await;
    assert_eq!(
        finished_run(client, answered.run.id).await.state,
        RunState::Completed
    );
    assert_eq!(note_nodes(client, &answered.root).await, 0);
    assert!(gent_calls(&fixture).is_empty());
    answered.daemon.stop().await;
}

/// External mail that wakes the chat, whose turn the user stops before its
/// model answers, is first read by the one-turn answer run that a child's
/// question starts next. That run cannot reply through the delivering
/// service, so the reply stays owed as if the run had staged the mail: the
/// mail stays held for the user's resume, and the resume asks for the reply
/// once and offers the Gent tool.
#[tokio::test]
async fn a_reply_is_owed_when_an_answer_run_reads_mail_a_stopped_turn_staged() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let config = configure(&fixture, &endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;

    // The mail wakes the idle root, whose turn the user stops while its
    // model request is open.
    let letter = letter(root.id, EXTERNAL, true);
    let receipt = accepted(deliver(&mut client, &letter).await);
    assert_eq!(receipt.disposition, ExternalDisposition::StartedTurn);
    let run = get_run(&mut client, receipt.run_id.expect("the started run")).await;
    let (_call, woken) = request(&listener).await;
    assert!(contents(&woken).contains(EXTERNAL), "{}", contents(&woken));
    assert!(offered(&woken).contains(&REPLY_TOOL.to_owned()));
    pause_run(&mut client, &run).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Paused
    );
    assert_eq!(state(&mut client, &letter).await, MailState::Staged);
    let cursor = mailbox(&mut client, root.id).await;
    assert!(cursor.read < cursor.consumed, "{cursor:?}");

    // A child's question starts an answer run, whose model is the first to
    // answer the external mail.
    user_mail(
        &mut client,
        (child.id, root.id),
        MailKind::Question,
        QUESTION,
    )
    .await;
    let (mut call, body) = request(&listener).await;
    let read = contents(&body);
    assert!(
        read.contains("You are paused by the user. Quip woke you for one turn"),
        "{read}"
    );
    assert!(read.contains(QUESTION), "{read}");
    assert!(read.contains(EXTERNAL), "{read}");
    assert_eq!(notes(&body, &letter), 0);
    say(&mut call, "The value is 42; I continue when resumed.").await;
    let returned = stopped_run(&mut client, root.id).await;
    assert_eq!((returned.id, returned.state), (run.id, RunState::Paused));
    assert_owed(&mut client, root.id, &letter).await;
    assert_eq!(note_nodes(&mut client, &root).await, 0);
    quiet(&listener).await;

    // The resume asks for the reply once, with the Gent tool.
    resume_run(&mut client, &returned).await;
    let (mut call, body) = request(&listener).await;
    assert_eq!(notes(&body, &letter), 1, "{}", contents(&body));
    assert!(offered(&body).contains(&REPLY_TOOL.to_owned()));
    let arguments = json!({"message_id": letter.message_id, "body": "Friday."});
    reply(&mut call, &tool("gent-reply", REPLY_TOOL, arguments)).await;
    let (mut call, body) = request(&listener).await;
    assert!(contents(&body).contains("Reply sent."), "{body}");
    say(&mut call, "Replied through Gent.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(gent_calls(&fixture), vec![format!("reply {}", root.id)]);
    assert_eq!(state(&mut client, &letter).await, MailState::Read);
    assert_eq!(note_nodes(&mut client, &root).await, 1);
    quiet(&listener).await;
    daemon.stop().await;
}

/// External mail delivered while a one-turn answer run is live joins that
/// run before its next model request, as other mail does. Its node carries
/// no framing, yet it tells the model that the reply waits for the next
/// full turn, never to use tools the run refuses; and the reply stays owed
/// to the resume, which asks for it once.
#[tokio::test]
async fn external_mail_that_joins_a_live_answer_run_waits_for_the_full_turn() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let config = configure(&fixture, &endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    let run = start_turn(&mut client, &root).await;
    let (_call, _) = request(&listener).await;
    pause_run(&mut client, &run).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Paused
    );

    // The child's question starts an answer run; the mail arrives while its
    // first request is open.
    user_mail(
        &mut client,
        (child.id, root.id),
        MailKind::Question,
        QUESTION,
    )
    .await;
    let (mut call, body) = request(&listener).await;
    assert!(!contents(&body).contains(EXTERNAL));
    let letter = letter(root.id, EXTERNAL, true);
    let receipt = accepted(deliver(&mut client, &letter).await);
    assert_eq!(receipt.disposition, ExternalDisposition::Queued);
    assert_eq!(receipt.run_id, Some(run.id));
    reply(&mut call, &tool("look", "ls", json!({}))).await;
    let (mut call, body) = request(&listener).await;
    let read = contents(&body);
    assert!(read.contains(EXTERNAL), "{read}");
    assert!(
        read.contains(&format!(
            "This message expects a reply, which this one-turn run cannot send: it refuses the tools of the service that delivered it. Reply at your next full turn with those tools, giving message_id {}.",
            letter.message_id
        )),
        "{read}"
    );
    assert!(
        read.contains("(reply at your next full turn, through its service)."),
        "{read}"
    );
    assert!(
        !read.contains("reply with the tools of the service"),
        "{read}"
    );
    say(&mut call, "The value is 42; I continue when resumed.").await;
    let returned = stopped_run(&mut client, root.id).await;
    assert_eq!((returned.id, returned.state), (run.id, RunState::Paused));
    assert_owed(&mut client, root.id, &letter).await;
    assert!(gent_calls(&fixture).is_empty());
    quiet(&listener).await;

    resume_run(&mut client, &returned).await;
    let (mut call, body) = request(&listener).await;
    assert_eq!(notes(&body, &letter), 1, "{}", contents(&body));
    assert!(offered(&body).contains(&REPLY_TOOL.to_owned()));
    say(&mut call, "I will reply in a moment.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(state(&mut client, &letter).await, MailState::Read);
    assert_eq!(note_nodes(&mut client, &root).await, 1);
    quiet(&listener).await;
    daemon.stop().await;
}

/// Reject a generation before it can respond, then summarize without copying
/// any IDs, bodies or instructions. Only Quip can recover the missing details.
async fn recover(call: &mut TcpStream, listener: &TcpListener) -> (TcpStream, Value) {
    let error = r#"{"error":{"code":"context_length_exceeded","message":"Fixture context capacity exceeded"}}"#;
    let response = format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{error}",
        error.len()
    );
    bounded(call.write_all(response.as_bytes())).await.unwrap();
    bounded(call.shutdown()).await.unwrap();
    let (mut summary, body) = request(listener).await;
    assert!(offered(&body).is_empty());
    say(&mut summary, "Earlier work was summarized.").await;
    let next = request(listener).await;
    assert!(contents(&next.1).contains("Earlier work was summarized."));
    next
}

#[tokio::test]
async fn recovery_preserves_deferred_reply_notices_until_the_first_full_response() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let config = configure(&fixture, &endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let root = fixture.session(&mut client).await;
    let child = finished_child(&mut client, &listener, root.id).await;
    let run = start_turn(&mut client, &root).await;
    let (_call, _) = request(&listener).await;
    pause_run(&mut client, &run).await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Paused
    );
    user_mail(
        &mut client,
        (child.id, root.id),
        MailKind::Question,
        QUESTION,
    )
    .await;
    let (mut call, _) = request(&listener).await;
    let first = letter(root.id, EXTERNAL, true);
    let second = letter(root.id, "Which build?", true);
    let notice = letter(root.id, "For information only.", false);
    let a = accepted(deliver(&mut client, &first).await);
    let b = accepted(deliver(&mut client, &second).await);
    accepted(deliver(&mut client, &notice).await);
    reply(&mut call, &tool("look", "ls", json!({}))).await;
    let (mut call, body) = request(&listener).await;
    assert!(contents(&body).contains(EXTERNAL));
    assert!(contents(&body).contains(&second.body));

    // The restricted turn read both requests. Its checkpoint has already
    // consumed their one-time mentions in the ordinary mailbox recap.
    reply(&mut call, &tool("again", "ls", json!({}))).await;
    let (mut call, _) = request(&listener).await;
    let (mut call, body) = recover(&mut call, &listener).await;
    assert!(contents(&body).contains(&a.mail_id.to_string()));
    say(&mut call, "The value is 42.").await;
    let paused = stopped_run(&mut client, root.id).await;
    assert_owed(&mut client, root.id, &first).await;
    assert_owed(&mut client, root.id, &second).await;
    assert!(gent_calls(&fixture).is_empty());

    // The full turn gets one reminder per request. Its first generation
    // fails before taking any action. The retry still needs both reminders.
    resume_run(&mut client, &paused).await;
    let (mut call, body) = request(&listener).await;
    assert_eq!(notes(&body, &first), 1);
    assert_eq!(notes(&body, &second), 1);
    let (mut call, body) = recover(&mut call, &listener).await;
    let text = contents(&body);
    assert_eq!(notes(&body, &first), 1);
    assert_eq!(notes(&body, &second), 1);
    assert_eq!(notes(&body, &notice), 0);
    assert!(!text.contains(EXTERNAL));
    assert!(!text.contains(&second.body));
    for id in [a.mail_id, b.mail_id] {
        assert!(text.contains(&format!("agent_mail_read {{\"mail\": [\"{id}\"]}}")));
    }
    let ids = json!({"mail": [a.mail_id, b.mail_id]});
    reply(&mut call, &tool("recover", "agent_mail_read", ids)).await;
    let (mut call, body) = request(&listener).await;
    assert!(contents(&body).contains(EXTERNAL));
    assert!(contents(&body).contains(&second.body));
    for letter in [&first, &second] {
        let args = json!({"message_id": letter.message_id, "body": "Confirmed."});
        reply(&mut call, &tool("respond", REPLY_TOOL, args)).await;
        (call, _) = request(&listener).await;
    }
    say(&mut call, "Replied.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );

    // A later compaction may retire the notices. Never ask or reply again.
    let later = start_turn(&mut client, &root).await;
    let (mut call, _) = request(&listener).await;
    let (mut call, body) = recover(&mut call, &listener).await;
    assert!(!contents(&body).contains(OWED));
    say(&mut call, "Done.").await;
    finished_run(&mut client, later.id).await;
    assert_eq!(note_nodes(&mut client, &root).await, 2);
    assert_eq!(gent_calls(&fixture).len(), 2);
    daemon.stop().await;
}
