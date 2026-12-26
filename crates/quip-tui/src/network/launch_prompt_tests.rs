//! The prompt a command line gives with `--continue`, `--session` or
//! `--resume` goes to the chat the launch opens once it is shown and the
//! chat flags have applied, as typed there; the startup picker's choice gets
//! it, and no later chat does.

use super::*;
use launch_prompt::{
    LAUNCH_PROMPT_WHILE_HELD, LAUNCH_PROMPT_WHILE_STOPPED, LAUNCH_PROMPT_WHILE_UNFINISHED,
    LAUNCH_PROMPT_WHILE_WORKING,
};

const MODEL: &str = "qwen4-standard";

fn hello() -> UserPrompt {
    UserPrompt::from("hello")
}

fn hello_message() -> Message {
    Message::text(Role::User, "hello")
}

/// `--model qwen4-standard --no-tools`.
fn model_and_no_tools() -> PreparedSetup {
    PreparedSetup {
        initial_id: None,
        models: chat_setup::ModelChoice {
            model: Some(MODEL.into()),
            thinking: None,
            scope: None,
        },
        name: None,
        tools: Some(no_tools()),
        approve: None,
    }
}

/// A terminal client launched against the fixture daemon.
struct Launched {
    actions: Option<mpsc::Sender<Action>>,
    updates: mpsc::Receiver<Update>,
    client: tokio::task::JoinHandle<()>,
    /// Every update received so far.
    received: Vec<Update>,
}

fn launch(paths: RuntimePaths, mode: LaunchMode, setup: PreparedSetup) -> Launched {
    let (actions, receiver) = mpsc::channel(8);
    let (updates, rx) = mpsc::channel(256);
    let client = tokio::spawn(work(
        paths,
        Launch {
            mode,
            setup,
            warnings: Vec::new(),
        },
        receiver,
        updates,
    ));
    Launched {
        actions: Some(actions),
        updates: rx,
        client,
        received: Vec::new(),
    }
}

impl Launched {
    /// Waits for the first update after those received that `done` accepts
    /// and returns it.
    async fn until(&mut self, done: impl Fn(&Update) -> bool) -> &Update {
        loop {
            let update = self.updates.recv().await.expect("the client stopped");
            let found = done(&update);
            self.received.push(update);
            if found {
                return self.received.last().unwrap();
            }
        }
    }

    async fn send(&self, action: Action) {
        self.actions.as_ref().unwrap().send(action).await.unwrap();
    }

    /// Stops the client and returns every update it sent.
    async fn stop(mut self) -> Vec<Update> {
        self.actions = None;
        (&mut self.client).await.unwrap();
        self.received.extend(drain(&mut self.updates));
        self.received
    }
}

/// A turn the chat `session_id` has not finished, on the branch `branch_id`.
fn unfinished(
    session_id: SessionId,
    branch_id: BranchId,
    state: RunState,
    pause_requested: bool,
) -> Run {
    Run {
        id: RunId::new(),
        session_id,
        branch_id,
        epoch: 1,
        state,
        reason: None,
        pause_requested,
        pause_reason: None,
        final_response: None,
        attempt_started_at: None,
        model_retry: None,
    }
}

/// A refusal for a read that fails once and then succeeds.
fn transient() -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, "transient")
}

fn transient_message() -> String {
    TuiError::from(transient()).to_string()
}

fn started(update: &Update) -> bool {
    matches!(update, Update::Run(Some(_)))
}

fn errors(updates: &[Update]) -> Vec<(&str, Option<&str>)> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Error { message, draft } => Some((message.as_str(), draft.as_deref())),
            _ => None,
        })
        .collect()
}

/// Where each request about the chat `id` came, by what it asked.
fn position(seen: &[ClientAction], id: SessionId, step: &str) -> usize {
    seen.iter()
        .position(|action| match action {
            ClientAction::BindSession { session_id } => step == "bind" && *session_id == id,
            ClientAction::Execute(command) => {
                step == "tools"
                    && matches!(&command.command, Command::SetChatTools { session_id, .. } if *session_id == id)
            }
            ClientAction::SetChatModels(update) => step == "model" && update.session_id == id,
            ClientAction::StartTurn(command) => {
                step == "turn"
                    && matches!(&command.command, Command::BeginTurn { session_id, .. } if *session_id == id)
            }
            _ => false,
        })
        .unwrap_or_else(|| panic!("no {step} request for the chat"))
}

/// `quip -c hello` and `quip --session ID hello` send the prompt to that
/// chat as a new turn, only after the chat is shown with the tool selection
/// and model the flags give it.
#[tokio::test]
async fn continue_and_session_send_the_prompt_after_the_chat_flags_apply() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for continued in [true, false] {
            let (directory, paths, listener) = fixture();
            let here = canonical(directory.path());
            let (chat, branch) = new_chat(SessionId::new(), BranchId::new(), &here, "last");
            let other = new_chat(SessionId::new(), BranchId::new(), "/", "elsewhere");
            let id = chat.id;
            let daemon = SharedDaemon::default();
            {
                let mut daemon = daemon.lock().unwrap();
                daemon.chats = vec![other, (chat, branch)];
                daemon.accept_turns = true;
            }
            let mut seen = serve_directory(listener, daemon.clone());
            let mode = if continued {
                LaunchMode::Continue {
                    cwd: directory.path().to_owned(),
                    initial_prompt: Some(hello()),
                }
            } else {
                LaunchMode::Resume {
                    session: Some(id),
                    initial_prompt: Some(hello()),
                }
            };
            let mut client = launch(paths, mode, model_and_no_tools());
            client.until(started).await;
            let updates = client.stop().await;
            assert!(errors(&updates).is_empty(), "{:?}", errors(&updates));
            let shown_at = updates
                .iter()
                .position(
                    |update| matches!(update, Update::Attached { session, .. } if session.id == id),
                )
                .expect("the chat is shown");
            assert!(shown_at < updates.iter().position(started).unwrap());
            let seen = drain_seen(&mut seen);
            let bind = position(&seen, id, "bind");
            let tools = position(&seen, id, "tools");
            let model = position(&seen, id, "model");
            let turn = position(&seen, id, "turn");
            assert!(bind < tools && tools < model && model < turn, "{seen:?}");
            let daemon = daemon.lock().unwrap();
            assert_eq!(daemon.turns, [(id, hello_message())]);
            assert!(daemon.tools.contains(&(id, no_tools())));
            assert_eq!(
                daemon.model_changes,
                [(id, ChatModelChange::Model(MODEL.into()))]
            );
        }
    })
    .await
    .unwrap();
}

/// `quip -c hello` while the daemon is away for an update opens no chat, so
/// the prompt returns to the editor, and the status names the update
/// instead of the connection error.
#[tokio::test]
async fn a_continue_launch_during_an_update_returns_its_prompt_and_names_the_update() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (directory, paths, listener) = fixture();
        drop(listener);
        record_update(&paths);
        let _ = std::fs::remove_file(paths.socket());
        let mode = LaunchMode::Continue {
            cwd: directory.path().to_owned(),
            initial_prompt: Some(hello()),
        };
        let mut client = launch(paths, mode, PreparedSetup::default());
        client
            .until(|update| matches!(update, Update::Error { .. }))
            .await;
        let updates = client.stop().await;
        assert_eq!(
            errors(&updates),
            [(
                "Updating Quip to 1e0240e8\u{2026} Try again when the daemon is back.",
                Some("hello")
            )]
        );
        assert!(
            updates
                .iter()
                .any(|update| matches!(update, Update::Connection(Some(_)))),
            "the progress row shows the update"
        );
    })
    .await
    .unwrap();
}

/// `quip -c hello` in a directory without a chat creates one there with the
/// flags' tool selection and sends the prompt to it.
#[tokio::test]
async fn continue_without_a_chat_creates_one_and_sends_the_prompt() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (directory, paths, listener) = fixture();
        let elsewhere = new_chat(SessionId::new(), BranchId::new(), "/", "elsewhere");
        let daemon = SharedDaemon::default();
        {
            let mut daemon = daemon.lock().unwrap();
            daemon.chats = vec![elsewhere];
            daemon.accept_turns = true;
        }
        let _seen = serve_directory(listener, daemon.clone());
        let mode = LaunchMode::Continue {
            cwd: directory.path().to_owned(),
            initial_prompt: Some(hello()),
        };
        let mut client = launch(paths, mode, model_and_no_tools());
        client.until(started).await;
        let updates = client.stop().await;
        assert!(errors(&updates).is_empty(), "{:?}", errors(&updates));
        let daemon = daemon.lock().unwrap();
        let (created, _) = daemon.chats.last().unwrap();
        assert_eq!(created.cwd, canonical(directory.path()));
        assert_eq!(daemon.turns, [(created.id, hello_message())]);
        assert!(daemon.tools.contains(&(created.id, no_tools())));
    })
    .await
    .unwrap();
}

/// `quip -r hello` sends the prompt to the chat chosen in the startup
/// picker, also after a choice that could not be opened, and not to a chat
/// opened later. The picker's search field never gets it.
#[tokio::test]
async fn the_startup_picker_choice_gets_the_prompt() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let chosen = new_chat(SessionId::new(), BranchId::new(), "/", "chosen");
        let later = new_chat(SessionId::new(), BranchId::new(), "/", "later");
        let (chosen_id, later_id) = (chosen.0.id, later.0.id);
        let daemon = SharedDaemon::default();
        {
            let mut daemon = daemon.lock().unwrap();
            daemon.chats = vec![chosen, later];
            daemon.accept_turns = true;
        }
        let _seen = serve_directory(listener, daemon.clone());
        let mode = LaunchMode::Resume {
            session: None,
            initial_prompt: Some(hello()),
        };
        let mut client = launch(paths, mode, PreparedSetup::default());
        // The fixture serves no ephemeral chats, so loading the picker fails.
        client
            .until(|update| matches!(update, Update::Error { .. }))
            .await;
        client.send(Action::Attach(SessionId::new())).await;
        client
            .until(|update| matches!(update, Update::Error { .. }))
            .await;
        client.send(Action::Attach(chosen_id)).await;
        client.until(started).await;
        client.send(Action::Attach(later_id)).await;
        client
            .until(|update| matches!(update, Update::Attached { session, .. } if session.id == later_id))
            .await;
        let updates = client.stop().await;
        for (message, draft) in errors(&updates) {
            assert_eq!(draft, None, "{message}");
        }
        assert_eq!(daemon.lock().unwrap().turns, [(chosen_id, hello_message())]);
    })
    .await
    .unwrap();
}

/// A chat with a turn it has not finished cannot start another, so the
/// prompt waits in the editor and the status says why, as when it is typed
/// there.
#[tokio::test]
async fn a_chat_with_an_unfinished_turn_keeps_the_prompt_in_the_editor() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for (state, pause_requested, status) in [
            (RunState::Paused, false, LAUNCH_PROMPT_WHILE_STOPPED),
            (RunState::Blocked, false, LAUNCH_PROMPT_WHILE_HELD),
            (RunState::Running, true, LAUNCH_PROMPT_WHILE_UNFINISHED),
            (RunState::Running, false, LAUNCH_PROMPT_WHILE_WORKING),
        ] {
            let (_directory, paths, listener) = fixture();
            let (chat, branch) = new_chat(SessionId::new(), BranchId::new(), "/", "busy");
            let id = chat.id;
            let daemon = SharedDaemon::default();
            {
                let mut daemon = daemon.lock().unwrap();
                daemon.runs = vec![unfinished(id, branch.id, state, pause_requested)];
                if state == RunState::Blocked {
                    daemon.goal = Some(GoalCard {
                        id: Some(GoalId::new()),
                        objective: "finish the fixture".into(),
                        status: GoalStatusKind::Blocked,
                        blocked_on: None,
                    });
                }
                daemon.chats = vec![(chat, branch)];
                daemon.accept_turns = true;
            }
            let mut seen = serve_directory(listener, daemon.clone());
            let mode = LaunchMode::Resume {
                session: Some(id),
                initial_prompt: Some(hello()),
            };
            let mut client = launch(paths, mode, PreparedSetup::default());
            client
                .until(|update| matches!(update, Update::Error { .. }))
                .await;
            let updates = client.stop().await;
            assert_eq!(errors(&updates), [(status, Some("hello"))], "{state:?}");
            assert!(shown(&updates).is_some());
            assert!(
                !drain_seen(&mut seen)
                    .iter()
                    .any(|action| matches!(action, ClientAction::StartTurn(_)))
            );
            assert!(daemon.lock().unwrap().turns.is_empty());
        }
    })
    .await
    .unwrap();
}

/// The daemon allows one unfinished turn per chat, on whichever branch, so
/// a turn paused or working on another branch keeps the prompt in the editor
/// too, and the status says to select that branch. A turn sent anyway would
/// be refused until that turn ends, and hold every later action meanwhile.
#[tokio::test]
async fn an_unfinished_turn_on_another_branch_keeps_the_prompt_in_the_editor() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for state in [RunState::Paused, RunState::Blocked, RunState::Running] {
            let (directory, paths, listener) = fixture();
            let (chat, branch) = new_chat(SessionId::new(), BranchId::new(), "/", "busy");
            let id = chat.id;
            let daemon = SharedDaemon::default();
            {
                let mut daemon = daemon.lock().unwrap();
                daemon.runs = vec![unfinished(id, BranchId::new(), state, false)];
                daemon.chats = vec![(chat, branch)];
                daemon.accept_turns = true;
            }
            let mut seen = serve_directory(listener, daemon.clone());
            let mode = LaunchMode::Resume {
                session: Some(id),
                initial_prompt: Some(hello()),
            };
            let mut client = launch(paths, mode, PreparedSetup::default());
            client
                .until(|update| match update {
                    Update::Error { .. } => true,
                    Update::Status(status) => status.contains("receipt pending"),
                    _ => false,
                })
                .await;
            // The user's next action goes ahead.
            client
                .send(Action::New {
                    cwd: directory.path().to_owned(),
                    prompt: None,
                })
                .await;
            client
                .until(|update| match update {
                    Update::Attached { session, .. } => session.id != id,
                    Update::Error { .. } => true,
                    _ => false,
                })
                .await;
            let updates = client.stop().await;
            assert_eq!(
                errors(&updates),
                [(OTHER_BRANCH_RUN, Some("hello"))],
                "{state:?}"
            );
            assert!(
                !drain_seen(&mut seen)
                    .iter()
                    .any(|action| matches!(action, ClientAction::StartTurn(_)))
            );
            assert!(daemon.lock().unwrap().turns.is_empty());
        }
    })
    .await
    .unwrap();
}

/// Enter after attachment can race with an unfinished turn on a different
/// branch. A definite refusal must free the worker for the next action.
#[tokio::test]
async fn a_typed_prompt_refused_for_another_branch_does_not_retry_forever() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (directory, paths, listener) = fixture();
        let (session, branch) = new_chat(SessionId::new(), BranchId::new(), "/", "busy");
        let id = session.id;
        let daemon = SharedDaemon::default();
        {
            let mut daemon = daemon.lock().unwrap();
            daemon.chats = vec![(session.clone(), branch.clone())];
            daemon.accept_turns = true;
        }
        let mut seen = serve_directory(listener, daemon.clone());
        let mode = LaunchMode::Resume {
            session: Some(id),
            initial_prompt: None,
        };
        let mut client = launch(paths, mode, PreparedSetup::default());
        client
            .until(|update| matches!(update, Update::Attached { .. }))
            .await;
        daemon.lock().unwrap().runs = vec![unfinished(id, BranchId::new(), RunState::Paused, true)];
        client
            .send(Action::Submit {
                review: None,
                check_goal: None,
                from_queue: None,
                session,
                branch,
                text: "keep this".into(),
                attachments: Vec::new(),
                supersede: None,
            })
            .await;
        client
            .until(|update| matches!(update, Update::Error { .. }))
            .await;
        client
            .send(Action::New {
                cwd: directory.path().to_owned(),
                prompt: None,
            })
            .await;
        client
            .until(|update| matches!(update, Update::Attached { session, .. } if session.id != id))
            .await;
        let updates = client.stop().await;
        assert_eq!(errors(&updates), [(OTHER_BRANCH_RUN, Some("keep this"))]);
        assert_eq!(
            drain_seen(&mut seen)
                .iter()
                .filter(|action| matches!(action, ClientAction::StartTurn(_)))
                .count(),
            1
        );
        assert!(daemon.lock().unwrap().turns.is_empty());
    })
    .await
    .unwrap();
}

/// A chat chosen in the startup picker that is shown and then fails a read
/// returns the prompt to the editor with the error. No chat gets it later,
/// the chosen one included.
#[tokio::test]
async fn a_picker_choice_that_fails_once_shown_returns_the_prompt() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let chosen = new_chat(SessionId::new(), BranchId::new(), "/", "chosen");
        let other = new_chat(SessionId::new(), BranchId::new(), "/", "other");
        let (chosen_id, other_id) = (chosen.0.id, other.0.id);
        let daemon = SharedDaemon::default();
        {
            let mut daemon = daemon.lock().unwrap();
            daemon.chats = vec![chosen, other];
            daemon.accept_turns = true;
            daemon.failures = vec![(
                |action| matches!(action, ClientAction::GetQueuedInputs { .. }),
                transient(),
            )];
        }
        let _seen = serve_directory(listener, daemon.clone());
        let mode = LaunchMode::Resume {
            session: None,
            initial_prompt: Some(hello()),
        };
        let mut client = launch(paths, mode, PreparedSetup::default());
        // The fixture serves no ephemeral chats, so loading the picker fails.
        client
            .until(|update| matches!(update, Update::Error { .. }))
            .await;
        client.send(Action::Attach(chosen_id)).await;
        client
            .until(|update| matches!(update, Update::Error { .. }))
            .await;
        let opened = |id: SessionId| {
            move |update: &Update| match update {
                Update::Attached { session, .. } => session.id == id,
                Update::Error { .. } => true,
                _ => false,
            }
        };
        for id in [other_id, chosen_id, other_id] {
            client.send(Action::Attach(id)).await;
            client.until(opened(id)).await;
        }
        let updates = client.stop().await;
        let errors = errors(&updates);
        let transient = transient_message();
        assert_eq!(errors[1..], [(transient.as_str(), Some("hello"))]);
        assert_eq!(errors[0].1, None);
        assert!(shown(&updates).is_some_and(|session| session.id == chosen_id));
        assert!(daemon.lock().unwrap().turns.is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_failed_queue_read_after_attach_keeps_the_new_editor_open() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (chat, branch) = new_chat(SessionId::new(), BranchId::new(), "/", "named");
        let id = chat.id;
        let daemon = SharedDaemon::default();
        {
            let mut daemon = daemon.lock().unwrap();
            daemon.chats = vec![(chat, branch)];
            daemon.failures = vec![(
                |action| matches!(action, ClientAction::GetQueuedInputs { .. }),
                transient(),
            )];
        }
        let _seen = serve_directory(listener, daemon);
        let mode = LaunchMode::Resume {
            session: Some(id),
            initial_prompt: None,
        };
        let mut client = launch(paths, mode, PreparedSetup::default());
        client
            .until(|update| {
                matches!(update, Update::Status(text) if text == &transient_message())
                    || matches!(update, Update::Error { .. })
            })
            .await;
        client
            .until(|update| matches!(update, Update::InputQueue { .. }))
            .await;
        let updates = client.stop().await;
        assert!(shown(&updates).is_some_and(|chat| chat.id == id));
        assert!(errors(&updates).is_empty());
    })
    .await
    .unwrap();
}

/// The chat `--session` names that is shown and then fails a read returns
/// the prompt to the editor once, with the error.
#[tokio::test]
async fn a_launch_chat_that_fails_once_shown_returns_the_prompt_once() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (chat, branch) = new_chat(SessionId::new(), BranchId::new(), "/", "named");
        let id = chat.id;
        let daemon = SharedDaemon::default();
        {
            let mut daemon = daemon.lock().unwrap();
            daemon.chats = vec![(chat, branch)];
            daemon.accept_turns = true;
            daemon.failures = vec![(
                |action| matches!(action, ClientAction::GetQueuedInputs { .. }),
                transient(),
            )];
        }
        let _seen = serve_directory(listener, daemon.clone());
        let mode = LaunchMode::Resume {
            session: Some(id),
            initial_prompt: Some(hello()),
        };
        let mut client = launch(paths, mode, PreparedSetup::default());
        client
            .until(|update| matches!(update, Update::Error { .. }))
            .await;
        // Opening it again sends no turn.
        client.send(Action::Attach(id)).await;
        client
            .until(|update| matches!(update, Update::Attached { .. } | Update::Error { .. }))
            .await;
        let updates = client.stop().await;
        let transient = transient_message();
        assert_eq!(errors(&updates), [(transient.as_str(), Some("hello"))]);
        assert!(daemon.lock().unwrap().turns.is_empty());
    })
    .await
    .unwrap();
}

/// A sub-agent's chat whose assignment could not be read when it was shown
/// reads it again for the prompt, as for typed text, so the prompt is still
/// guidance. When the second read fails too, the prompt waits in the editor
/// with the error.
#[tokio::test]
async fn a_sub_agent_chat_reads_its_assignment_again_for_the_prompt() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for failed_reads in [1, 2] {
            let (_directory, paths, listener) = fixture();
            let parent = new_chat(SessionId::new(), BranchId::new(), "/", "parent");
            let parent_id = parent.0.id;
            let (mut child, branch) = new_chat(SessionId::new(), BranchId::new(), "/", "Builder");
            child.parent_id = Some(parent_id);
            child.root_id = parent_id;
            let child_id = child.id;
            let mut record = child_record(parent_id, AgentState::Running);
            record.id = child_id;
            let daemon = SharedDaemon::default();
            {
                let mut daemon = daemon.lock().unwrap();
                daemon.chats = vec![parent, (child, branch)];
                daemon.agents = vec![record];
                daemon.accept_turns = true;
                let get_agent: fn(&ClientAction) -> bool =
                    |action| matches!(action, ClientAction::GetAgent { .. });
                daemon.failures = vec![(get_agent, transient()); failed_reads];
            }
            let _seen = serve_directory(listener, daemon.clone());
            let mode = LaunchMode::Resume {
                session: Some(child_id),
                initial_prompt: Some(hello()),
            };
            let mut client = launch(paths, mode, PreparedSetup::default());
            client
                .until(|update| {
                    matches!(update, Update::MailDelivery(_) | Update::Error { .. })
                        || started(update)
                })
                .await;
            let updates = client.stop().await;
            let daemon = daemon.lock().unwrap();
            assert!(daemon.turns.is_empty(), "{failed_reads}");
            if failed_reads == 1 {
                assert!(errors(&updates).is_empty(), "{:?}", errors(&updates));
                let [(from, args)] = daemon.mail.as_slice() else {
                    panic!("expected one mail: {:?}", daemon.mail);
                };
                assert_eq!(*from, parent_id);
                assert_eq!(args.recipient, Some(child_id));
                assert_eq!(args.kind, MailKind::Update);
            } else {
                let transient = transient_message();
                assert_eq!(errors(&updates), [(transient.as_str(), Some("hello"))]);
                assert!(daemon.mail.is_empty());
            }
        }
    })
    .await
    .unwrap();
}

/// In a sub-agent's chat the prompt is guidance from the user, as typed
/// text there is, not a turn of its own.
#[tokio::test]
async fn a_sub_agent_chat_gets_the_prompt_as_guidance() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let parent = new_chat(SessionId::new(), BranchId::new(), "/", "parent");
        let parent_id = parent.0.id;
        let (mut child, branch) = new_chat(SessionId::new(), BranchId::new(), "/", "Builder");
        child.parent_id = Some(parent_id);
        child.root_id = parent_id;
        let child_id = child.id;
        let mut record = child_record(parent_id, AgentState::Running);
        record.id = child_id;
        let daemon = SharedDaemon::default();
        {
            let mut daemon = daemon.lock().unwrap();
            daemon.chats = vec![parent, (child, branch)];
            daemon.agents = vec![record];
            daemon.accept_turns = true;
        }
        let _seen = serve_directory(listener, daemon.clone());
        let mode = LaunchMode::Resume {
            session: Some(child_id),
            initial_prompt: Some(hello()),
        };
        let mut client = launch(paths, mode, PreparedSetup::default());
        let notice = client
            .until(|update| matches!(update, Update::MailDelivery(_)))
            .await;
        let Update::MailDelivery(notice) = notice else {
            unreachable!()
        };
        assert_eq!(notice, "Sent to Builder.");
        let updates = client.stop().await;
        assert!(errors(&updates).is_empty(), "{:?}", errors(&updates));
        let daemon = daemon.lock().unwrap();
        assert!(daemon.turns.is_empty());
        let [(from, args)] = daemon.mail.as_slice() else {
            panic!("expected one mail: {:?}", daemon.mail);
        };
        assert_eq!(*from, parent_id);
        assert_eq!(args.recipient, Some(child_id));
        assert_eq!(args.kind, MailKind::Update);
        assert_eq!(args.body, "hello");
    })
    .await
    .unwrap();
}

/// When the chat `--session` names has lost its directory and the user
/// forks it into this one, the fork gets the prompt.
#[tokio::test]
async fn the_fork_a_missing_directory_makes_gets_the_prompt() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (directory, paths, listener) = fixture();
        let gone_path = directory.path().join("gone").display().to_string();
        let (gone, branch) = new_chat(SessionId::new(), BranchId::new(), &gone_path, "old work");
        let gone_id = gone.id;
        let daemon = SharedDaemon::default();
        {
            let mut daemon = daemon.lock().unwrap();
            daemon.chats = vec![(gone, branch)];
            daemon.accept_turns = true;
        }
        let _seen = serve_directory(listener, daemon.clone());
        let mode = LaunchMode::Resume {
            session: Some(gone_id),
            initial_prompt: Some(hello()),
        };
        let mut client = launch(paths, mode, PreparedSetup::default());
        client
            .until(|update| matches!(update, Update::DirectoryMissing(_)))
            .await;
        let Some(Update::DirectoryMissing(question)) = client.received.pop() else {
            unreachable!()
        };
        client
            .send(Action::AnswerDirectory {
                question,
                choice: DirectoryChoice::Fork,
            })
            .await;
        client.until(started).await;
        let updates = client.stop().await;
        assert!(errors(&updates).is_empty(), "{:?}", errors(&updates));
        let daemon = daemon.lock().unwrap();
        let (fork, _) = daemon.chats.last().unwrap();
        assert_ne!(fork.id, gone_id);
        assert_eq!(daemon.turns, [(fork.id, hello_message())]);
    })
    .await
    .unwrap();
}

/// A prompt whose chat cannot be opened returns to the editor with the
/// reason, rather than being lost.
#[tokio::test]
async fn a_prompt_for_a_chat_that_cannot_be_opened_returns_to_the_editor() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (mut chat, branch) = new_chat(SessionId::new(), BranchId::new(), "/", "deleted");
        chat.archived = true;
        let id = chat.id;
        let daemon = SharedDaemon::default();
        {
            let mut daemon = daemon.lock().unwrap();
            daemon.chats = vec![(chat, branch)];
            daemon.accept_turns = true;
        }
        let _seen = serve_directory(listener, daemon.clone());
        let mode = LaunchMode::Resume {
            session: Some(id),
            initial_prompt: Some(hello()),
        };
        let mut client = launch(paths, mode, PreparedSetup::default());
        client
            .until(|update| matches!(update, Update::Error { .. }))
            .await;
        let updates = client.stop().await;
        let refusal =
            format!("This chat was deleted. Restore it with quip session unarchive {id}.");
        assert_eq!(errors(&updates), [(refusal.as_str(), Some("hello"))]);
        assert!(daemon.lock().unwrap().turns.is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn only_the_original_launch_can_submit_a_file_documenting_markers() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for new in [true, false] {
            let (directory, paths, listener) = fixture();
            let cwd = directory.path().to_owned();
            std::fs::write(
                cwd.join("example.rs"),
                "// /secret fixture\n// secret`demo`",
            )
            .unwrap();
            let mut prompt = UserPrompt::with_files(&["example.rs".into()], &cwd).unwrap();
            prompt.append_invocation("Explain this");
            let expected = Message::text(Role::User, prompt.text.as_str());
            assert!(!launch_prompt::blocked_launch(&prompt));
            assert!(launch_prompt::blocked(&prompt.text, &prompt.attachments));
            let mut copied = UserPrompt::from(prompt.text.clone());
            copied.restore_prefix(prompt.input_prefix());
            assert!(launch_prompt::blocked_launch(&copied));
            let mut changed = prompt.clone();
            changed.text = changed.text.replace("demo", "edit");
            assert!(launch_prompt::blocked_launch(&changed));
            let mut direct = prompt.clone();
            direct.text.push_str(" /secret fixture");
            assert!(launch_prompt::blocked_launch(&direct));
            assert!(launch_prompt::check_expansion(&prompt, "secret`demo`".into()).is_err());

            let daemon = SharedDaemon::default();
            daemon.lock().unwrap().accept_turns = true;
            let mode = if new {
                LaunchMode::New {
                    cwd,
                    ephemeral: false,
                    initial_prompt: Some(prompt),
                }
            } else {
                let (chat, branch) = session();
                let id = chat.id;
                daemon.lock().unwrap().chats = vec![(chat, branch)];
                LaunchMode::Resume {
                    session: Some(id),
                    initial_prompt: Some(prompt),
                }
            };
            let _seen = serve_directory(listener, daemon.clone());
            let mut client = launch(paths, mode, PreparedSetup::default());
            client.until(started).await;
            let updates = client.stop().await;
            assert!(errors(&updates).is_empty());
            let daemon = daemon.lock().unwrap();
            assert_eq!(daemon.turns.len(), 1);
            assert_eq!(daemon.turns[0].1, expected);
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn marked_launch_input_never_reaches_expansion_uploads_or_recovery() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for initial in [
            UserPrompt::from("/review secret`FIXTURE`"),
            UserPrompt::from("/secret FIXTURE"),
            UserPrompt::from("value secret```\nFIXTURE\n```"),
            UserPrompt::new(
                "hello".into(),
                vec![Attachment::text("notes".into(), "/secret FIXTURE".into())],
            ),
            UserPrompt::new(
                "hello".into(),
                vec![Attachment::text("secret`FIXTURE`".into(), "notes".into())],
            ),
        ] {
            let (_directory, paths, listener) = fixture();
            let (chat, branch) = session();
            let id = chat.id;
            let daemon = SharedDaemon::default();
            daemon.lock().unwrap().chats = vec![(chat, branch)];
            let mut seen = serve_directory(listener, daemon.clone());
            let mode = LaunchMode::Resume {
                session: Some(id),
                initial_prompt: Some(initial),
            };
            let mut client = launch(paths, mode, PreparedSetup::default());
            client
                .until(|u| matches!(u, Update::Warning(w) if w == launch_prompt::BLOCKED))
                .await;
            let updates = client.stop().await;
            assert!(updates.iter().all(|u| !matches!(
                u,
                Update::SubmittingAttachments(..) | Update::Error { draft: Some(_), .. }
            )));
            assert!(drain_seen(&mut seen).iter().all(|a| !matches!(
                a,
                ClientAction::ExpandPromptTemplate { .. }
                    | ClientAction::StoreTextBlob { .. }
                    | ClientAction::StoreImageBlob { .. }
                    | ClientAction::StartTurn(_)
            )));
            assert!(daemon.lock().unwrap().turns.is_empty());
        }
    })
    .await
    .unwrap();
}

#[test]
fn expanded_secret_markers_are_rejected_even_across_the_input_prefix() {
    let mut p = UserPrompt::from("/review");
    p.prepend_stdin("prefix secr");
    assert!(launch_prompt::check_expansion(&p, "et`FIXTURE`".into()).is_err());
    assert!(launch_prompt::check_expansion(&p, "/secret FIXTURE".into()).is_err());
    assert_eq!(
        launch_prompt::check_expansion(&p, "ordinary".into()).unwrap(),
        "ordinary"
    );
}
