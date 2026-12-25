//! The chat flags apply again to each root chat that a user's choice opens
//! after the launch chat, all but the name, and each line they give about a
//! chat is shown once for that chat.

use super::*;

const MODEL: &str = "qwen4-standard";

/// `--model qwen4-standard`, with `tools` and `name`.
fn flags(tools: Option<ToolFlags>, name: Option<&str>) -> PreparedSetup {
    PreparedSetup {
        initial_id: None,
        models: chat_setup::ModelChoice {
            model: Some(MODEL.into()),
            thinking: None,
            scope: None,
        },
        name: name.map(Into::into),
        tools,
        approve: None,
    }
}

fn model_write() -> String {
    format!("SetChatModels {:?}", ChatModelChange::Model(MODEL.into()))
}

fn kept(id: SessionId) -> String {
    format!(
        "This chat keeps its saved tool selection: --no-tools. Run quip session tools {id} --reset to clear it."
    )
}

/// A client started with `setup` whose launch chat is shown, and the daemon
/// that serves it and the other chats.
struct FlagsCase {
    directory: tempfile::TempDir,
    worker: Worker,
    updates: mpsc::Receiver<Update>,
    seen: mpsc::UnboundedReceiver<ClientAction>,
    daemon: SharedDaemon,
    launch: Session,
}

async fn flags_case(
    setup: PreparedSetup,
    others: &[(Session, Branch)],
    saved: &[(SessionId, ToolFlags)],
) -> FlagsCase {
    let (directory, paths, listener) = fixture();
    let here = canonical(directory.path());
    let (launch, branch) = new_chat(SessionId::new(), BranchId::new(), &here, "launch");
    let daemon = SharedDaemon::default();
    {
        let mut daemon = daemon.lock().unwrap();
        daemon.chats.push((launch.clone(), branch));
        daemon.chats.extend_from_slice(others);
        daemon.tools.extend_from_slice(saved);
    }
    let seen = serve_directory(listener, daemon.clone());
    let mut worker = worker(paths);
    let (updates, rx) = mpsc::channel(256);
    worker.updates = updates;
    worker.chat_flags = chat_flags::ChatFlags::launch(setup, Vec::new());
    worker.attach(launch.id).await.unwrap();
    let mut case = FlagsCase {
        directory,
        worker,
        updates: rx,
        seen,
        daemon,
        launch,
    };
    let updates = drain(&mut case.updates);
    assert!(shown(&updates).is_some(), "the launch chat is shown");
    drain_seen(&mut case.seen);
    case
}

impl FlagsCase {
    async fn run(&mut self, action: Action) -> (Vec<Update>, Vec<ClientAction>) {
        self.worker.handle(action).await.unwrap();
        (drain(&mut self.updates), drain_seen(&mut self.seen))
    }

    /// The chat and its active branch as the daemon holds them now.
    fn chat(&self, id: SessionId) -> (Session, Branch) {
        self.daemon
            .lock()
            .unwrap()
            .chats
            .iter()
            .find(|(session, _)| session.id == id)
            .cloned()
            .unwrap()
    }

    fn save_tools(&self, id: SessionId, flags: ToolFlags) {
        let mut daemon = self.daemon.lock().unwrap();
        daemon.tools.retain(|(chat, _)| *chat != id);
        daemon.tools.push((id, flags));
    }
}

fn root(cwd: &str, name: &str) -> (Session, Branch) {
    new_chat(SessionId::new(), BranchId::new(), cwd, name)
}

/// What the client asked of the chat `id` to apply the flags: the reads of
/// its tool selection and its tool, model and name writes, in order.
fn flag_requests(seen: &[ClientAction], id: SessionId) -> Vec<String> {
    seen.iter()
        .filter_map(|action| match action {
            ClientAction::GetChatTools { session_id } if *session_id == id => {
                Some("GetChatTools".to_owned())
            }
            ClientAction::SetChatModels(update) if update.session_id == id => {
                Some(format!("SetChatModels {:?}", update.change))
            }
            ClientAction::OpenEphemeral {
                request: command, ..
            }
            | ClientAction::Execute(command) => match &command.command {
                Command::SetChatTools {
                    session_id, flags, ..
                } if *session_id == id => Some(format!("SetChatTools {}", flags.describe())),
                Command::RenameSession {
                    session_id, name, ..
                } if *session_id == id => Some(format!("RenameSession {name}")),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// The ID of the chat the client created or forked.
fn made(seen: &[ClientAction]) -> SessionId {
    seen.iter()
        .find_map(|action| match action {
            ClientAction::OpenEphemeral {
                request: command, ..
            }
            | ClientAction::Execute(command) => match &command.command {
                Command::CreateSession { id, .. } | Command::ForkSession { id, .. } => Some(*id),
                _ => None,
            },
            _ => None,
        })
        .expect("a chat was made")
}

/// The warning lines after the chat `id` is shown, which must be the chat
/// shown. Any other refusal fails the test.
fn warnings_after(updates: &[Update], id: SessionId) -> Vec<String> {
    let mut attached = None;
    let mut warnings = Vec::new();
    for update in updates {
        match update {
            Update::Attached { session, .. } => attached = Some(session.id),
            Update::Warning(message) => {
                assert_eq!(attached, Some(id), "{message} comes after the chat");
                warnings.push(message.clone());
            }
            Update::Error { message, .. } => panic!("unexpected error: {message}"),
            Update::ChatFlagsFailed(message) => panic!("unexpected failure: {message}"),
            _ => {}
        }
    }
    assert_eq!(attached, Some(id), "the chat is shown");
    warnings
}

/// `/resume ID` of a root chat after the launch chat gives it the tool and
/// model flags, with the warning for the different selection it had saved,
/// and leaves its name, which only the launch chat gets.
#[tokio::test]
async fn a_root_chat_resumed_after_the_launch_chat_gets_the_flags_but_not_the_name() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let other = root("/", "other");
        let id = other.0.id;
        let mut case = flags_case(
            flags(Some(no_tools()), Some("launch name")),
            &[other],
            &[(id, exclude_foo())],
        )
        .await;
        let launch = case.launch.id;
        assert_eq!(
            case.daemon.lock().unwrap().renames,
            [(launch, "launch name".to_owned())]
        );

        let (updates, seen) = case.run(Action::Attach(id)).await;
        assert_eq!(
            flag_requests(&seen, id),
            [
                "GetChatTools".to_owned(),
                "SetChatTools --no-tools".to_owned(),
                model_write()
            ]
        );
        assert_eq!(warnings_after(&updates, id), [REPLACED_FOO]);
        assert_eq!(case.daemon.lock().unwrap().renames.len(), 1);

        // Choosing it again finds the flags saved and writes nothing.
        case.save_tools(id, no_tools());
        let (updates, seen) = case.run(Action::Attach(id)).await;
        assert_eq!(
            flag_requests(&seen, id),
            ["GetChatTools".to_owned(), model_write()]
        );
        assert!(warnings_after(&updates, id).is_empty());
    })
    .await
    .unwrap();
}

/// A sub-agent chat chosen in the picker keeps its own tools and model.
#[tokio::test]
async fn a_sub_agent_chat_chosen_after_the_launch_chat_keeps_its_own_flags() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut case = flags_case(flags(Some(no_tools()), None), &[], &[]).await;
        let (mut child, branch) = root("/", "child");
        child.parent_id = Some(case.launch.id);
        child.root_id = case.launch.id;
        let id = child.id;
        case.daemon.lock().unwrap().chats.push((child, branch));
        case.save_tools(id, exclude_foo());

        let (updates, seen) = case.run(Action::Attach(id)).await;
        assert!(flag_requests(&seen, id).is_empty(), "{seen:?}");
        assert!(warnings_after(&updates, id).is_empty());
        // Only the launch chat got the model flag.
        assert_eq!(case.daemon.lock().unwrap().model_changes.len(), 1);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_update_leaves_a_saved_chat_alone_and_restricts_the_next_blank_chat() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (directory, paths, listener) = fixture();
        let cwd = directory.path().to_owned();
        let saved = root(&canonical(&cwd), "saved");
        let id = saved.0.id;
        let daemon = SharedDaemon::default();
        {
            let mut state = daemon.lock().unwrap();
            state.trust_by_default = true;
            state.chats.push(saved);
            state.tools.push((id, exclude_foo()));
        }
        let mut seen = serve_directory(listener, daemon);
        let launch = Launch {
            mode: LaunchMode::Resume {
                session: Some(id),
                initial_prompt: None,
            },
            setup: PreparedSetup {
                tools: Some(no_tools()),
                approve: Some(false),
                ..Default::default()
            },
            warnings: Vec::new(),
        };
        let (actions, receiver) = mpsc::channel(8);
        let (updates, mut rx) = mpsc::channel(256);
        let (_, work) = prepare(paths, launch, Some(id), None, receiver, updates, None);
        let client = tokio::spawn(work);
        let next = async |rx: &mut mpsc::Receiver<Update>| loop {
            if let Update::Attached { session, .. } = rx.recv().await.unwrap() {
                break session.id;
            }
        };
        assert_eq!(next(&mut rx).await, id);
        let first = drain_seen(&mut seen);
        assert!(flag_requests(&first, id).is_empty());
        assert!(
            !first
                .iter()
                .any(|action| matches!(action, ClientAction::SetProjectTrust(_)))
        );

        actions
            .send(Action::New { cwd, prompt: None })
            .await
            .unwrap();
        let blank = next(&mut rx).await;
        assert_ne!(blank, id);
        let later = drain_seen(&mut seen);
        assert!(later.iter().any(|action| matches!(
            action,
            ClientAction::OpenEphemeral { request, .. } if matches!(
                &request.command, Command::CreateSession { id, tools: Some(tools), .. }
                    if *id == blank && *tools == no_tools()
            )
        )));
        assert!(later.iter().any(|action| matches!(
            action,
            ClientAction::SetProjectTrust(update) if update.session_id == blank
                && update.choice == ProjectTrustChoice::UntrustSession
        )));
        drop(actions);
        client.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn returning_to_a_parent_keeps_its_flags_even_after_cancelling_a_picker_choice() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for via_panel in [true, false] {
            let mut case = flags_case(flags(Some(no_tools()), None), &[], &[]).await;
            let path = case.directory.path().join("gone");
            let parent = root(path.to_str().unwrap(), "parent");
            let id = parent.0.id;
            let (mut child, branch) = root("/", "child");
            child.parent_id = Some(id);
            child.root_id = id;
            {
                let mut daemon = case.daemon.lock().unwrap();
                daemon.chats.push(parent);
                daemon.chats.push((child.clone(), branch));
            }
            case.save_tools(id, exclude_foo());
            let (updates, _) = case.run(Action::Attach(child.id)).await;
            assert_eq!(shown(&updates).unwrap().id, child.id);

            // Cancelling is local to the editor. The worker sees no answer
            // before the directory returns and the user follows the link.
            let (updates, seen) = case.run(Action::Attach(id)).await;
            assert!(
                updates
                    .iter()
                    .any(|u| matches!(u, Update::DirectoryMissing(_)))
            );
            assert!(flag_requests(&seen, id).is_empty());
            std::fs::create_dir(path).unwrap();
            let action = if via_panel {
                Action::AttachAgent(id)
            } else {
                Action::AgentActivity {
                    session: child,
                    action: crate::agents::Action::Parent,
                    draft: "/agents parent".into(),
                    ceiling: None,
                }
            };
            let (updates, seen) = case.run(action).await;
            assert_eq!(shown(&updates).unwrap().id, id);
            assert!(flag_requests(&seen, id).is_empty(), "{seen:?}");

            // Selecting the root explicitly still applies the launch flags.
            let (_, seen) = case.run(Action::Attach(id)).await;
            assert_eq!(
                flag_requests(&seen, id),
                [
                    "GetChatTools".to_owned(),
                    "SetChatTools --no-tools".to_owned(),
                    model_write()
                ]
            );
        }
    })
    .await
    .unwrap();
}

/// `/new` creates its chat with the tool flags, in the command that creates
/// it, so only the model flags are written after it.
#[tokio::test]
async fn a_new_chat_is_created_with_the_tool_flags_and_gets_the_model_flags() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut case = flags_case(flags(Some(no_tools()), Some("launch name")), &[], &[]).await;
        let cwd = case.directory.path().to_owned();
        let (updates, seen) = case.run(Action::New { cwd, prompt: None }).await;
        let id = made(&seen);
        assert!(seen.iter().any(|action| matches!(
            action,
            ClientAction::OpenEphemeral { request: command, .. } if matches!(
                &command.command,
                Command::CreateSession { tools: Some(tools), environment: None, .. } if *tools == no_tools()
            )
        )));
        assert_eq!(flag_requests(&seen, id), [model_write()]);
        assert!(warnings_after(&updates, id).is_empty());
        assert_eq!(case.daemon.lock().unwrap().renames.len(), 1);
    })
    .await
    .unwrap();
}

/// The name the chat the client created was given in the command that
/// created it.
fn created_name(seen: &[ClientAction]) -> String {
    seen.iter()
        .find_map(|action| match action {
            ClientAction::OpenEphemeral {
                request: command, ..
            }
            | ClientAction::Execute(command) => match &command.command {
                Command::CreateSession { name, .. } => Some(name.clone()),
                _ => None,
            },
            _ => None,
        })
        .expect("a chat was created")
}

/// The launch chat the client creates gets the name in the command that
/// creates it, so no rename follows, and a chat `/new` creates after it gets
/// none.
#[tokio::test]
async fn the_launch_chat_is_created_with_the_name_and_a_later_new_chat_without_it() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (directory, paths, listener) = fixture();
        let daemon = SharedDaemon::default();
        let mut seen = serve_directory(listener, daemon.clone());
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(256);
        worker.updates = updates;
        let reserved = SessionId::new();
        let mut setup = flags(None, Some("launch name"));
        setup.initial_id = Some(reserved);
        worker.chat_flags = chat_flags::ChatFlags::launch(setup, Vec::new());
        let cwd = directory.path().to_owned();
        worker
            .handle(Action::New {
                cwd: cwd.clone(),
                prompt: None,
            })
            .await
            .unwrap();
        worker.chat_flags.launch_step_done(false);
        let actions = drain_seen(&mut seen);
        let launch = made(&actions);
        assert!(warnings_after(&drain(&mut rx), launch).is_empty());
        assert_eq!(created_name(&actions), "launch name");
        assert_eq!(launch, reserved);
        assert_eq!(flag_requests(&actions, launch), [model_write()]);
        assert!(daemon.lock().unwrap().renames.is_empty());

        worker
            .handle(Action::New { cwd, prompt: None })
            .await
            .unwrap();
        let actions = drain_seen(&mut seen);
        let later = made(&actions);
        assert!(warnings_after(&drain(&mut rx), later).is_empty());
        assert_eq!(created_name(&actions), "");
        assert_ne!(later, reserved);
        assert_eq!(flag_requests(&actions, later), [model_write()]);
        assert!(daemon.lock().unwrap().renames.is_empty());
    })
    .await
    .unwrap();
}

/// `/clone` and `/fork` copy the source chat's own selection, which the
/// tool flags then replace, with the warning that names it.
#[tokio::test]
async fn forks_and_clones_get_the_tool_flags_with_a_warning_for_the_copied_selection() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut case = flags_case(flags(Some(no_tools()), None), &[], &[]).await;
        // Another client changed the shown chat's selection.
        case.save_tools(case.launch.id, exclude_foo());
        let (session, branch) = case.chat(case.launch.id);
        let (updates, seen) = case
            .run(Action::ApplyTree {
                session,
                branch,
                mutation: TreeMutation::Clone,
            })
            .await;
        let clone = made(&seen);
        assert_eq!(
            flag_requests(&seen, clone),
            [
                "GetChatTools".to_owned(),
                "SetChatTools --no-tools".to_owned(),
                model_write()
            ]
        );
        assert_eq!(warnings_after(&updates, clone), [REPLACED_FOO]);

        let bar = ToolFlags {
            exclude: vec!["bar".into()],
            ..ToolFlags::default()
        };
        case.save_tools(clone, bar);
        let (session, branch) = case.chat(clone);
        let (updates, seen) = case
            .run(Action::ApplyTree {
                session,
                branch,
                mutation: TreeMutation::Fork(NodeId::new()),
            })
            .await;
        let fork = made(&seen);
        assert_eq!(
            flag_requests(&seen, fork),
            [
                "GetChatTools".to_owned(),
                "SetChatTools --no-tools".to_owned(),
                model_write()
            ]
        );
        assert_eq!(
            warnings_after(&updates, fork),
            ["Saved tool selection for this chat replaced: --exclude-tools bar \u{2192} --no-tools"]
        );
    })
    .await
    .unwrap();
}

/// A warning already shown for a chat is not shown again when the chat is
/// opened again, but another chat whose saved selection the flags replace
/// the same way names the replacement too, so none is replaced silently.
#[tokio::test]
async fn each_warning_the_flags_give_is_shown_once_per_chat() {
    tokio::time::timeout(Duration::from_secs(10), async {
        // Without chat flags, each restricted chat names its own selection.
        let (first, second) = (root("/", "first"), root("/", "second"));
        let (one, two) = (first.0.id, second.0.id);
        let mut case = flags_case(
            PreparedSetup::default(),
            &[first, second],
            &[(one, no_tools()), (two, no_tools())],
        )
        .await;
        let launch = case.launch.id;
        let (updates, _) = case.run(Action::Attach(one)).await;
        assert_eq!(warnings_after(&updates, one), [kept(one)]);
        let (updates, _) = case.run(Action::Attach(launch)).await;
        assert!(warnings_after(&updates, launch).is_empty());
        let (updates, seen) = case.run(Action::Attach(one)).await;
        assert_eq!(flag_requests(&seen, one), ["GetChatTools"]);
        assert!(warnings_after(&updates, one).is_empty());
        let (updates, _) = case.run(Action::Attach(two)).await;
        assert_eq!(warnings_after(&updates, two), [kept(two)]);

        // With them, a second chat whose same selection is replaced names
        // the replacement as the first did.
        let (first, second) = (root("/", "first"), root("/", "second"));
        let (one, two) = (first.0.id, second.0.id);
        let mut case = flags_case(
            flags(Some(no_tools()), None),
            &[first, second],
            &[(one, exclude_foo()), (two, exclude_foo())],
        )
        .await;
        let (updates, _) = case.run(Action::Attach(one)).await;
        assert_eq!(warnings_after(&updates, one), [REPLACED_FOO]);
        let (updates, seen) = case.run(Action::Attach(two)).await;
        assert!(flag_requests(&seen, two).contains(&"SetChatTools --no-tools".to_owned()));
        assert_eq!(warnings_after(&updates, two), [REPLACED_FOO]);
    })
    .await
    .unwrap();
}

/// A model flag the daemon refuses for a later chat leaves that chat open
/// with the tool flags that applied: the replacement's warning comes first,
/// then an error line, and the status keeps no error.
#[tokio::test]
async fn a_flag_refused_for_a_later_chat_is_an_error_line_and_the_chat_stays_open() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let other = root("/", "other");
        let id = other.0.id;
        let mut case = flags_case(
            flags(Some(no_tools()), None),
            &[other],
            &[(id, exclude_foo())],
        )
        .await;
        case.daemon.lock().unwrap().models_refusal = Some(ProtocolError::new(
            ErrorCode::InvalidRequest,
            "fixture refusal",
        ));
        let (updates, _) = case.run(Action::Attach(id)).await;
        let lines: Vec<String> = updates
            .iter()
            .filter_map(|update| match update {
                Update::Attached { session, .. } => Some(format!("attached {}", session.id)),
                Update::Warning(message) => Some(format!("warning {message}")),
                Update::ChatFlagsFailed(message) => Some(format!("failed {message}")),
                Update::Error { message, .. } => Some(format!("error {message}")),
                _ => None,
            })
            .collect();
        assert_eq!(
            lines,
            [
                format!("attached {id}"),
                format!("warning {REPLACED_FOO}"),
                "failed InvalidRequest: fixture refusal".to_owned(),
            ]
        );
        assert_eq!(case.worker.attached.as_ref().map(|chat| chat.id), Some(id));
        assert!(
            case.daemon
                .lock()
                .unwrap()
                .tools
                .contains(&(id, no_tools()))
        );
    })
    .await
    .unwrap();
}

/// The same refusal is shown once for each chat it keeps a flag from: not
/// again when that chat is opened again, but again for another chat.
#[tokio::test]
async fn a_refused_flag_is_shown_once_for_each_chat() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (first, second) = (root("/", "first"), root("/", "second"));
        let (one, two) = (first.0.id, second.0.id);
        let mut case = flags_case(flags(None, None), &[first, second], &[]).await;
        let mut failures = Vec::new();
        for id in [one, case.launch.id, one, two] {
            case.daemon.lock().unwrap().models_refusal = Some(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "fixture refusal",
            ));
            let (updates, _) = case.run(Action::Attach(id)).await;
            for update in updates {
                if let Update::ChatFlagsFailed(message) = update {
                    failures.push((id, message));
                }
            }
        }
        let refusal = "InvalidRequest: fixture refusal".to_owned();
        let launch = case.launch.id;
        assert_eq!(
            failures,
            [
                (one, refusal.clone()),
                (launch, refusal.clone()),
                (two, refusal)
            ]
        );
    })
    .await
    .unwrap();
}

/// A persistent tool refusal slows only that chat's automatic rebinds.
#[test]
fn tool_selection_retry_is_bounded_and_resets_for_a_new_attach() {
    let mut flags = chat_flags::ChatFlags::default();
    let id = SessionId::new();
    let other = SessionId::new();
    let mut now = Instant::now();
    for millis in [500, 1000, 2000, 4000, 4000] {
        flags.tools_failed(id, now);
        let due = now + Duration::from_millis(millis);
        assert!(flags.waiting_for_tools(Some(id), due - Duration::from_millis(1)));
        assert!(!flags.waiting_for_tools(Some(id), due));
        assert!(!flags.waiting_for_tools(Some(other), now));
        assert!(!flags.waiting_for_tools(None, now));
        now = due;
    }
    flags.tools_failed(id, now);
    flags.chosen(id);
    assert!(!flags.waiting_for_tools(Some(id), now));
    flags.tools_failed(id, now);
    assert!(!flags.waiting_for_tools(Some(id), now + Duration::from_millis(500)));
}

/// A chat whose tool selection the flags could not set, because the daemon
/// refused to read or to write it, is not shown, since it could run with
/// tools they exclude, and no later flag applies to it. Its bind is tried
/// again, as after a failed bind, and it is shown once its selection is set,
/// with the warning for the one the flags replaced.
#[tokio::test]
async fn a_later_chat_whose_tool_selection_was_not_set_is_not_shown_until_it_is() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let busy = || ProtocolError::new(ErrorCode::Busy, "journal busy");
        let other = root("/", "other");
        let id = other.0.id;
        let mut case = flags_case(
            flags(Some(no_tools()), None),
            &[other],
            &[(id, exclude_foo())],
        )
        .await;
        let launch = case.launch.id;
        case.daemon.lock().unwrap().tools_refusal = Some(busy());
        let started = Instant::now();
        let error = case.worker.handle(Action::Attach(id)).await.unwrap_err();
        assert!(error.to_string().contains("journal busy"), "{error}");
        assert!(
            case.worker
                .chat_flags
                .waiting_for_tools(Some(id), started + Duration::from_millis(250))
        );
        // The retry reads the selection, and its write is refused.
        case.daemon.lock().unwrap().refusals.push_back(busy());
        let retry = Instant::now();
        let error = case.worker.refresh().await.unwrap_err();
        assert!(error.to_string().contains("journal busy"), "{error}");
        assert!(
            case.worker
                .chat_flags
                .waiting_for_tools(Some(id), retry + Duration::from_millis(500))
        );
        assert!(shown(&drain(&mut case.updates)).is_none());
        assert_eq!(
            case.worker.attached.as_ref().map(|chat| chat.id),
            Some(launch)
        );
        assert_eq!(case.worker.pending_attach, Some(id));
        {
            let daemon = case.daemon.lock().unwrap();
            assert!(daemon.tools.contains(&(id, exclude_foo())));
            assert!(daemon.model_changes.iter().all(|(chat, _)| *chat != id));
        }
        let seen = drain_seen(&mut case.seen);
        assert_eq!(
            flag_requests(&seen, id),
            [
                "GetChatTools".to_owned(),
                "GetChatTools".to_owned(),
                "SetChatTools --no-tools".to_owned()
            ]
        );

        case.worker.refresh().await.unwrap();
        let (updates, seen) = (drain(&mut case.updates), drain_seen(&mut case.seen));
        assert_eq!(warnings_after(&updates, id), [REPLACED_FOO]);
        assert_eq!(
            flag_requests(&seen, id),
            [
                "GetChatTools".to_owned(),
                "SetChatTools --no-tools".to_owned(),
                model_write()
            ]
        );
        assert!(case.worker.pending_attach.is_none());
        assert!(!case.worker.chat_flags.waiting_for_tools(Some(id), retry));
    })
    .await
    .unwrap();
}

/// An explicit reset of an unreadable selection races another client's
/// repair. The automatic rebind must not replace that client's restrictions.
#[tokio::test]
async fn a_rebind_preserves_a_concurrently_repaired_tool_selection() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for lost_reply in [false, true] {
            let (_directory, paths, listener) = fixture();
            let chat = root("/", "launch");
            let id = chat.0.id;
            let daemon = SharedDaemon::default();
            {
                let mut daemon = daemon.lock().unwrap();
                daemon.chats.push(chat);
                // Both the initial read and the confirmation fail to decode.
                for _ in 0..2 {
                    daemon.failures.push((
                        |action| matches!(action, ClientAction::GetChatTools { .. }),
                        ProtocolError::new(
                            ErrorCode::Internal,
                            "serialization error: unknown field",
                        ),
                    ));
                }
                if lost_reply {
                    daemon.hang_ups = 1;
                } else {
                    daemon
                        .refusals
                        .push_back(ProtocolError::new(ErrorCode::Conflict, "selection changed"));
                }
            }
            let mut seen = serve_directory(listener, daemon.clone());
            let mut worker = worker(paths);
            let (updates, mut rx) = mpsc::channel(128);
            worker.updates = updates;
            worker.chat_flags =
                chat_flags::ChatFlags::launch(launch_tools_setup(ToolFlags::default()), Vec::new());
            worker.deferred_prompt = Some((id, UserPrompt::from("launch prompt")));
            worker.attach(id).await.unwrap_err();
            assert_eq!(worker.pending_attach, Some(id));
            assert!(drain_seen(&mut seen).iter().any(|action| matches!(
                action, ClientAction::Execute(command) if matches!(
                    &command.command, Command::SetChatTools { expected_revision: u64::MAX, .. }
                )
            )));
            daemon.lock().unwrap().tools = vec![(id, no_tools())];

            worker.refresh().await.unwrap();
            assert_eq!(flag_requests(&drain_seen(&mut seen), id), ["GetChatTools"]);
            assert_eq!(daemon.lock().unwrap().tools, [(id, no_tools())]);
            let updates = drain(&mut rx);
            assert_eq!(shown(&updates).unwrap().id, id);
            assert!(updates.iter().any(|update| matches!(
                update, Update::Warning(message) if *message == kept(id)
            )));
            assert!(updates.iter().any(|update| matches!(
                update, Update::Error { draft: Some(draft), .. } if draft == "launch prompt"
            )));
            assert!(worker.pending.is_none());
            assert!(worker.pending_attach.is_none());

            // A new explicit open still gets the command line's flags.
            worker.handle(Action::Attach(id)).await.unwrap();
            assert_eq!(daemon.lock().unwrap().tools, [(id, ToolFlags::default())]);
        }
    })
    .await
    .unwrap();
}

/// The launch chat, too, is shown only once its tool selection is set, and
/// it gets its model and name then.
#[tokio::test]
async fn the_launch_chat_is_not_shown_until_its_tool_selection_is_set() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let (launch, branch) = root("/", "launch");
        let id = launch.id;
        let daemon = SharedDaemon::default();
        {
            let mut daemon = daemon.lock().unwrap();
            daemon.chats.push((launch, branch));
            daemon.tools.push((id, exclude_foo()));
            daemon.tools_refusal = Some(ProtocolError::new(ErrorCode::Busy, "journal busy"));
        }
        let _seen = serve_directory(listener, daemon.clone());
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        worker.chat_flags =
            chat_flags::ChatFlags::launch(flags(Some(no_tools()), Some("launch name")), Vec::new());
        assert!(worker.attach(id).await.is_err());
        // Keep the retry beyond this test's timeout, so even a delayed
        // worker tick must leave the chat hidden. Then force the refresh.
        worker
            .chat_flags
            .tools_failed(id, Instant::now() + Duration::from_secs(60));
        worker.tick().await.unwrap();
        assert!(shown(&drain(&mut rx)).is_none());
        assert_eq!(worker.pending_attach, Some(id));
        {
            let daemon = daemon.lock().unwrap();
            assert!(daemon.renames.is_empty() && daemon.model_changes.is_empty());
        }

        worker.refresh().await.unwrap();
        assert_eq!(warnings_after(&drain(&mut rx), id), [REPLACED_FOO]);
        let daemon = daemon.lock().unwrap();
        assert!(daemon.tools.contains(&(id, no_tools())));
        assert_eq!(daemon.renames, [(id, "launch name".to_owned())]);
        assert_eq!(daemon.model_changes.len(), 1);
    })
    .await
    .unwrap();
}

/// A chat chosen with `/resume` whose directory is gone gets no flags; the
/// fork the user's answer makes in another directory gets them instead.
#[tokio::test]
async fn the_fork_made_for_a_resumed_chat_whose_directory_is_gone_gets_the_flags() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut case = flags_case(flags(Some(no_tools()), None), &[], &[]).await;
        let gone_path = case.directory.path().join("gone").display().to_string();
        let gone = root(&gone_path, "old work");
        let gone_id = gone.0.id;
        case.daemon.lock().unwrap().chats.push(gone);
        let (updates, seen) = case.run(Action::Attach(gone_id)).await;
        assert!(flag_requests(&seen, gone_id).is_empty());
        let Some(Update::DirectoryMissing(question)) = updates
            .into_iter()
            .find(|update| matches!(update, Update::DirectoryMissing(_)))
        else {
            panic!("expected a directory question");
        };
        let (updates, seen) = case
            .run(Action::AnswerDirectory {
                question,
                choice: DirectoryChoice::Fork,
            })
            .await;
        let fork = made(&seen);
        assert_eq!(
            flag_requests(&seen, fork),
            [
                "GetChatTools".to_owned(),
                "SetChatTools --no-tools".to_owned(),
                model_write()
            ]
        );
        assert!(flag_requests(&seen, gone_id).is_empty());
        assert!(warnings_after(&updates, fork).is_empty());
    })
    .await
    .unwrap();
}

/// `/import` opens the chat it made, or found made before, with the flags,
/// so a restricted imported chat names the selection it keeps.
#[tokio::test]
async fn an_imported_chat_gets_the_chat_flags() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (directory, paths, listener) = fixture();
        let file = directory.path().join("chat.jsonl");
        std::fs::write(&file, b"{}\n").unwrap();
        let (imported, branch) = session();
        let id = imported.id;
        let (closed, _) = mpsc::unbounded_channel();
        let server = serve_imports(
            listener,
            vec![(imported.clone(), branch)],
            Default::default(),
            preview(None, "/"),
            imported,
            closed,
        );
        let mut worker = worker(paths);
        let (updates, mut rx) = mpsc::channel(64);
        worker.updates = updates;
        // The launch chat was shown already.
        worker.chat_flags = chat_flags::ChatFlags::default();
        worker
            .handle(Action::Import {
                path: file,
                display: "chat.jsonl".into(),
            })
            .await
            .unwrap();
        let updates = drain(&mut rx);
        assert_eq!(warnings_after(&updates, id), [kept(id)]);
        assert!(updates.iter().any(|update| matches!(
            update,
            Update::Transferred(message) if message == "Session imported from: chat.jsonl"
        )));
        server.abort();
    })
    .await
    .unwrap();
}

/// The warnings that resolving the flags gave before the terminal started
/// come first after the launch chat, before the chat's own, and a later chat
/// does not repeat them.
#[tokio::test]
async fn warnings_from_resolving_the_flags_follow_the_launch_chat_only() {
    tokio::time::timeout(Duration::from_secs(10), async {
        const RESOLVED: &str = "No models match pattern \"nomatch*\"";
        let (_directory, paths, listener) = fixture();
        let (launch, branch) = root("/", "restricted");
        let other = root("/", "other");
        let (id, other_id) = (launch.id, other.0.id);
        let daemon = SharedDaemon::default();
        {
            let mut daemon = daemon.lock().unwrap();
            daemon.chats = vec![(launch, branch), other];
            daemon.tools = vec![(id, no_tools())];
        }
        let _seen = serve_directory(listener, daemon);
        let (actions, receiver) = mpsc::channel(8);
        let (updates, mut rx) = mpsc::channel(256);
        let client = tokio::spawn(work(
            paths,
            Launch {
                mode: LaunchMode::Resume {
                    session: Some(id),
                    initial_prompt: None,
                },
                setup: PreparedSetup::default(),
                warnings: vec![RESOLVED.into()],
            },
            receiver,
            updates,
        ));
        let mut lines = Vec::new();
        loop {
            match rx.recv().await.expect("the client stopped") {
                Update::Attached { session, .. } => lines.push(format!("attached {}", session.id)),
                Update::Warning(message) => {
                    let done = message == kept(id);
                    lines.push(message);
                    if done {
                        break;
                    }
                }
                Update::Error { message, .. } => panic!("unexpected error: {message}"),
                _ => {}
            }
        }
        assert_eq!(lines, [format!("attached {id}"), RESOLVED.into(), kept(id)]);

        actions.send(Action::Attach(other_id)).await.unwrap();
        drop(actions);
        client.await.unwrap();
        let rest = drain(&mut rx);
        assert!(warnings_after(&rest, other_id).is_empty());
    })
    .await
    .unwrap();
}

/// A client started with `quip -nt -n 'launch name'` and a pattern warning,
/// whose launch is `mode`. It runs until the launch's first refusal, then
/// opens what `next` gives the fixture's directory and `other`, a root chat
/// it serves, and stops. Returns the updates after the refusal, the
/// requests the client made and the daemon.
async fn after_a_refused_launch(
    mode: LaunchMode,
    next: impl FnOnce(&std::path::Path, SessionId) -> Vec<Action>,
) -> (Vec<Update>, Vec<ClientAction>, SharedDaemon, SessionId) {
    let (directory, paths, listener) = fixture();
    let other = root("/", "other");
    let other_id = other.0.id;
    let daemon = SharedDaemon::default();
    daemon.lock().unwrap().chats.push(other);
    let mut seen = serve_directory(listener, daemon.clone());
    let (actions, receiver) = mpsc::channel(8);
    let (updates, mut rx) = mpsc::channel(256);
    let client = tokio::spawn(work(
        paths,
        Launch {
            mode,
            setup: flags(Some(no_tools()), Some("launch name")),
            warnings: vec![PATTERN_WARNING.into()],
        },
        receiver,
        updates,
    ));
    loop {
        match rx.recv().await.expect("the client stopped") {
            Update::Error { .. } => break,
            Update::Attached { .. } => panic!("no chat is shown before the refusal"),
            _ => {}
        }
    }
    for action in next(directory.path(), other_id) {
        actions.send(action).await.unwrap();
    }
    drop(actions);
    client.await.unwrap();
    let updates = drain(&mut rx);
    let seen = drain_seen(&mut seen);
    (updates, seen, daemon, other_id)
}

const PATTERN_WARNING: &str = "No models match pattern \"nomatch*\"";

/// When the chat `--session` names cannot be opened, the launch is over:
/// the chat the user opens next with `/resume` or `/new` gets every flag
/// but the name, which applies only to the chat chosen at startup, and
/// shows the warnings from resolving them.
#[tokio::test]
async fn a_chat_opened_after_the_launch_chat_could_not_be_opened_gets_no_name() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let gone = LaunchMode::Resume {
            session: Some(SessionId::new()),
            initial_prompt: None,
        };
        let (updates, _, daemon, other) =
            after_a_refused_launch(gone.clone(), |_, other| vec![Action::Attach(other)]).await;
        assert_eq!(warnings_after(&updates, other), [PATTERN_WARNING]);
        {
            let daemon = daemon.lock().unwrap();
            assert!(daemon.renames.is_empty());
            assert!(daemon.tools.contains(&(other, no_tools())));
            assert_eq!(
                daemon.model_changes,
                [(other, ChatModelChange::Model(MODEL.into()))]
            );
        }

        let (updates, seen, daemon, _) = after_a_refused_launch(gone, |directory, _| {
            vec![Action::New {
                cwd: directory.to_owned(),
                prompt: None,
            }]
        })
        .await;
        let new = made(&seen);
        assert_eq!(warnings_after(&updates, new), [PATTERN_WARNING]);
        let daemon = daemon.lock().unwrap();
        assert!(daemon.renames.is_empty());
        assert!(daemon.tools.contains(&(new, no_tools())));
        assert_eq!(
            daemon.model_changes,
            [(new, ChatModelChange::Model(MODEL.into()))]
        );
    })
    .await
    .unwrap();
}

/// A chat chosen in the startup picker is the launch chat, also after an
/// earlier choice could not be opened, so it gets the name.
#[tokio::test]
async fn a_startup_picker_choice_after_one_that_could_not_be_opened_is_the_launch_chat() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let picker = LaunchMode::Resume {
            session: None,
            initial_prompt: None,
        };
        let (updates, _, daemon, other) = after_a_refused_launch(picker, |_, other| {
            vec![Action::Attach(SessionId::new()), Action::Attach(other)]
        })
        .await;
        let shown: Vec<_> = updates
            .iter()
            .filter_map(|update| match update {
                Update::Attached { session, .. } => Some(session.id),
                _ => None,
            })
            .collect();
        assert_eq!(shown, [other]);
        let daemon = daemon.lock().unwrap();
        assert_eq!(daemon.renames, [(other, "launch name".to_owned())]);
        assert!(daemon.tools.contains(&(other, no_tools())));
    })
    .await
    .unwrap();
}
