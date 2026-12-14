#![cfg(feature = "client")]
//! The requests the shared turn preparation makes, against a scripted
//! daemon: which slash commands it expands as templates, what it freezes in
//! the turn, how it finds the chat to continue, how it checks the chat's
//! stored directory, how it gives a chat the tool flags, and how it reads a
//! text blob.

use quip_runtime::{
    Client, RuntimeError, RuntimePaths,
    chat_setup::{Diagnostic, ModelChoice, PreparedSetup},
    prompt::UserPrompt,
    turn::{self, SelectedSession, SessionSelection},
};
use quip_types::*;
use std::{path::Path, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    time::timeout,
};

type Reply = Result<ServerResult, ProtocolError>;

/// Answers each request with the next scripted reply and returns the
/// requests it saw.
async fn scripted(
    replies: Vec<Reply>,
    exercise: impl AsyncFnOnce(&mut Client),
) -> Vec<ClientAction> {
    let directory = tempfile::Builder::new()
        .prefix("quip-turn-")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = RuntimePaths::new(directory.path(), directory.path().join("config")).unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream: BufReader<UnixStream> = BufReader::new(stream);
        let mut seen = Vec::new();
        for result in replies {
            let mut frame = Vec::new();
            assert!(stream.read_until(b'\n', &mut frame).await.unwrap() > 0);
            let request: ClientRequest = serde_json::from_slice(&frame).unwrap();
            seen.push(request.action);
            let mut bytes = serde_json::to_vec(&ServerResponse {
                version: PROTOCOL_VERSION,
                request_id: request.request_id,
                result,
            })
            .unwrap();
            bytes.push(b'\n');
            stream.get_mut().write_all(&bytes).await.unwrap();
        }
        seen
    });
    timeout(Duration::from_secs(10), async {
        let mut client = Client::connect(&paths).await.unwrap();
        exercise(&mut client).await;
        drop(client);
        server.await.unwrap()
    })
    .await
    .unwrap()
}

fn session(cwd: &Path, updated_at: TimestampMs) -> Session {
    let id = SessionId::new();
    Session {
        id,
        root_id: id,
        parent_id: None,
        copied_from: None,
        cwd: cwd.to_str().unwrap().to_owned(),
        name: String::new(),
        environment: None,
        binding: None,
        active_branch: BranchId::new(),
        metadata_revision: 1,
        created_at: updated_at,
        updated_at,
        archived: false,
    }
}

fn branch(session: &Session, context_revision: Revision) -> Branch {
    Branch {
        id: session.active_branch,
        session_id: session.id,
        head: None,
        context_revision,
    }
}

fn begun(command: &CommandRequest) -> (Revision, &Message) {
    let Command::BeginTurn {
        expected_revision,
        message,
        ..
    } = &command.command
    else {
        panic!("expected a BeginTurn, got {command:?}");
    };
    (*expected_revision, message)
}

/// The reply to the read of a chat's tool selection, for a chat that saved
/// none.
fn no_tools(chat: &Session) -> Reply {
    tools(chat, ToolFlags::default())
}

fn tools(chat: &Session, flags: ToolFlags) -> Reply {
    Ok(ServerResult::ChatTools(ChatToolsState {
        session_id: chat.id,
        record: ToolFlagRecord {
            revision: u64::from(!flags.is_default()),
            flags,
        },
        ancestors: Vec::new(),
    }))
}

fn selected(session: Session, ephemeral: bool) -> SelectedSession {
    SelectedSession { session, ephemeral }
}

fn only_text(message: &Message) -> &str {
    let [ContentBlock::Text { text, .. }] = message.content.as_slice() else {
        panic!("expected one text block, got {:?}", message.content);
    };
    text
}

#[tokio::test]
async fn a_template_candidate_is_expanded_and_frozen_with_the_branch_revision() {
    let chat = session(Path::new("/"), 1);
    let replies = vec![
        Ok(ServerResult::Branch(branch(&chat, 7))),
        Ok(ServerResult::ExpandedPrompt(Some("Pause politely.".into()))),
    ];
    let mut turn = None;
    let seen = scripted(replies, async |client| {
        turn = Some(
            turn::prepare_turn(
                client,
                &chat,
                RunId::new(),
                UserPrompt::from("/pause now"),
                turn::template_candidate,
                |_| {},
            )
            .await
            .unwrap(),
        );
    })
    .await;
    assert!(matches!(
        &seen[..],
        [ClientAction::GetBranch { branch_id }, ClientAction::ExpandPromptTemplate { session_id, input, templates_only: false }]
            if *branch_id == chat.active_branch && *session_id == chat.id && input == "/pause now"
    ));
    let turn = turn.unwrap();
    let (revision, message) = begun(&turn);
    assert_eq!(revision, 7);
    assert_eq!(only_text(message), "Pause politely.");
}

#[tokio::test]
async fn a_narrower_template_check_sends_the_prompt_as_written() {
    let chat = session(Path::new("/"), 1);
    let replies = vec![Ok(ServerResult::Branch(branch(&chat, 3)))];
    let mut turn = None;
    let seen = scripted(replies, async |client| {
        turn = Some(
            turn::prepare_turn(
                client,
                &chat,
                RunId::new(),
                UserPrompt::from("/pause now"),
                |input| turn::template_candidate(input).filter(|name| *name != "pause"),
                |_| {},
            )
            .await
            .unwrap(),
        );
    })
    .await;
    assert!(matches!(&seen[..], [ClientAction::GetBranch { .. }]));
    let turn = turn.unwrap();
    let (revision, message) = begun(&turn);
    assert_eq!(revision, 3);
    assert_eq!(only_text(message), "/pause now");
}

/// A `/skill:` command whose skill cannot be read is reported, then expanded
/// as a template only; a daemon from before `templates_only` answers the
/// same error, and the command is sent as typed.
#[tokio::test]
async fn an_unreadable_skill_is_reported_and_then_tried_as_a_template_only() {
    let chat = session(Path::new("/"), 1);
    let unreadable = || {
        Err(ProtocolError::new(
            ErrorCode::InvalidRequest,
            skill_block::skill_load_error("fix", "the file changed"),
        ))
    };
    for (expansion, sent) in [
        (
            Ok(ServerResult::ExpandedPrompt(Some("Template text.".into()))),
            "Template text.",
        ),
        (unreadable(), "/skill:fix now"),
    ] {
        let replies = vec![
            Ok(ServerResult::Branch(branch(&chat, 2))),
            unreadable(),
            expansion,
        ];
        let mut reported = Vec::new();
        let mut turn = None;
        let seen = scripted(replies, async |client| {
            turn = Some(
                turn::prepare_turn(
                    client,
                    &chat,
                    RunId::new(),
                    UserPrompt::from("/skill:fix now"),
                    turn::template_candidate,
                    |message| reported.push(message.to_owned()),
                )
                .await
                .unwrap(),
            );
        })
        .await;
        assert!(
            matches!(
                &seen[..],
                [
                    ClientAction::GetBranch { .. },
                    ClientAction::ExpandPromptTemplate {
                        templates_only: false,
                        ..
                    },
                    ClientAction::ExpandPromptTemplate {
                        templates_only: true,
                        ..
                    },
                ]
            ),
            "{seen:?}"
        );
        assert_eq!(
            reported,
            [skill_block::skill_load_error("fix", "the file changed")]
        );
        let turn = turn.unwrap();
        assert_eq!(only_text(begun(&turn).1), sent);
    }
}

#[tokio::test]
async fn an_empty_expansion_or_a_foreign_branch_refuses_the_turn() {
    let chat = session(Path::new("/"), 1);
    let replies = vec![
        Ok(ServerResult::Branch(branch(&chat, 1))),
        Ok(ServerResult::ExpandedPrompt(Some(" \n".into()))),
    ];
    let mut error = None;
    scripted(replies, async |client| {
        error = turn::prepare_turn(
            client,
            &chat,
            RunId::new(),
            "/review".into(),
            turn::template_candidate,
            |_| {},
        )
        .await
        .err();
    })
    .await;
    assert_eq!(error.unwrap().to_string(), "expanded prompt is empty");

    let other = session(Path::new("/"), 1);
    let replies = vec![Ok(ServerResult::Branch(branch(&other, 1)))];
    let mut error = None;
    scripted(replies, async |client| {
        error = turn::prepare_turn(
            client,
            &chat,
            RunId::new(),
            "hello".into(),
            turn::template_candidate,
            |_| {},
        )
        .await
        .err();
    })
    .await;
    assert_eq!(
        error.unwrap().to_string(),
        "daemon returned a branch outside the selected chat"
    );
}

#[tokio::test]
async fn continue_pages_to_the_newest_root_chat_in_the_directory() {
    let here = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let mut deleted = session(here.path(), 9);
    deleted.archived = true;
    let mut child = session(here.path(), 8);
    child.parent_id = Some(deleted.id);
    let other = session(elsewhere.path(), 7);
    let wanted = session(here.path(), 6);
    let replies = vec![
        Ok(ServerResult::Sessions(vec![deleted, child, other.clone()])),
        Ok(ServerResult::Sessions(vec![wanted.clone()])),
        no_tools(&wanted),
    ];
    let mut found = None;
    let seen = scripted(replies, async |client| {
        let paths = RuntimePaths::new(here.path(), here.path().join("config")).unwrap();
        found = Some(
            turn::select_session(
                client,
                &paths,
                SessionSelection::Continue {
                    cwd: here.path().to_owned(),
                },
                &PreparedSetup::default(),
                true,
                &mut Vec::new(),
            )
            .await
            .unwrap(),
        );
    })
    .await;
    assert_eq!(found, Some(selected(wanted.clone(), false)));
    assert!(matches!(
        &seen[..],
        [
            ClientAction::ListSessionPage { before: None, limit: 128 },
            ClientAction::ListSessionPage { before: Some(cursor), limit: 128 },
            ClientAction::GetChatTools { session_id },
        ] if cursor.id == other.id && cursor.updated_at == other.updated_at && *session_id == wanted.id
    ));
}

#[tokio::test]
async fn continue_without_a_chat_in_the_directory_says_so() {
    let here = tempfile::tempdir().unwrap();
    let mut error = None;
    scripted(
        vec![Ok(ServerResult::Sessions(Vec::new()))],
        async |client| {
            let paths = RuntimePaths::new(here.path(), here.path().join("config")).unwrap();
            error = turn::select_session(
                client,
                &paths,
                SessionSelection::Continue {
                    cwd: here.path().to_owned(),
                },
                &PreparedSetup::default(),
                true,
                &mut Vec::new(),
            )
            .await
            .err();
        },
    )
    .await;
    assert_eq!(
        error.unwrap().to_string(),
        "no previous chat exists for this working directory"
    );
}

#[tokio::test]
async fn only_the_first_chat_a_process_opens_takes_the_flags_name() {
    let chat = session(Path::new("/"), 1);
    let setup = PreparedSetup {
        name: Some("Foo".into()),
        ..PreparedSetup::default()
    };
    let bound = || {
        Ok(ServerResult::BoundSession {
            session: chat.clone(),
            ephemeral: false,
        })
    };
    let select = |first| {
        let setup = &setup;
        let chat = &chat;
        async move |client: &mut Client| {
            let paths = RuntimePaths::new(Path::new("/tmp"), Path::new("/tmp/config")).unwrap();
            let selected = turn::select_session(
                client,
                &paths,
                SessionSelection::Existing(chat.id),
                setup,
                first,
                &mut Vec::new(),
            )
            .await
            .unwrap();
            assert_eq!(selected, self::selected(chat.clone(), false));
        }
    };

    // A chat the process switches to later keeps its own name.
    let seen = scripted(vec![bound(), no_tools(&chat)], select(false)).await;
    assert!(matches!(
        &seen[..],
        [ClientAction::BindSession { session_id }, ClientAction::GetChatTools { .. }]
            if *session_id == chat.id
    ));

    let mut renamed = chat.clone();
    renamed.name = "Foo".into();
    renamed.metadata_revision = 2;
    let replies = vec![
        bound(),
        no_tools(&chat),
        Ok(ServerResult::Session(chat.clone())),
        Ok(ServerResult::Command(Box::new(CommandOutcome {
            command_id: CommandId::new(),
            first_event: 1,
            last_event: 1,
            result: CommandResult::Session(renamed),
        }))),
    ];
    let seen = scripted(replies, select(true)).await;
    let [
        ClientAction::BindSession { .. },
        ClientAction::GetChatTools { .. },
        ClientAction::GetSession { session_id },
        ClientAction::Execute(rename),
    ] = &seen[..]
    else {
        panic!("expected a bind, two reads and a rename, got {seen:?}");
    };
    assert_eq!(*session_id, chat.id);
    assert!(matches!(
        &rename.command,
        Command::RenameSession { session_id, expected_revision: 1, name }
            if *session_id == chat.id && name == "Foo"
    ));
}

#[tokio::test]
async fn the_flags_leave_a_chat_alone_when_it_cannot_be_found() {
    let missing = SessionId::new();
    let setup = PreparedSetup {
        initial_id: None,
        models: ModelChoice {
            model: Some("local/model".into()),
            thinking: Some(ThinkingLevel::High),
            scope: None,
        },
        name: Some("Foo".into()),
        tools: Some(ToolFlags {
            no_tools: Some(NoTools::All),
            ..ToolFlags::default()
        }),
        approve: None,
    };
    let refused = Err(ProtocolError {
        code: ErrorCode::NotFound,
        message: "This chat was deleted.".into(),
        detail: None,
    });
    let mut error = None;
    let seen = scripted(vec![refused], async |client| {
        let paths = RuntimePaths::new(Path::new("/tmp"), Path::new("/tmp/config")).unwrap();
        error = turn::select_session(
            client,
            &paths,
            SessionSelection::Existing(missing),
            &setup,
            true,
            &mut Vec::new(),
        )
        .await
        .err();
    })
    .await;
    assert!(
        matches!(
            &error,
            Some(RuntimeError::Remote(ProtocolError {
                code: ErrorCode::NotFound,
                ..
            }))
        ),
        "{error:?}"
    );
    assert!(matches!(
        &seen[..],
        [ClientAction::BindSession { session_id }] if *session_id == missing
    ));
}

fn with_override(mut chat: Session, cwd_override: &Path) -> Session {
    chat.binding = Some(SessionBinding {
        environment_revision: 1,
        environment_bound_at: 0,
        environment_source: EnvironmentSource::Created,
        cwd_override: Some(cwd_override.to_str().unwrap().into()),
    });
    chat
}

/// A chat whose stored directory is gone is refused before the flags change
/// it. A directory override that exists stands in for it, and an ephemeral
/// chat has no stored directory to check.
#[tokio::test]
async fn a_chat_whose_stored_directory_is_missing_is_refused_before_the_flags() {
    let root = tempfile::tempdir().unwrap();
    let gone = root.path().join("gone");
    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let setup = PreparedSetup {
        name: Some("Foo".into()),
        ..PreparedSetup::default()
    };
    let paths = RuntimePaths::new(root.path(), root.path().join("config")).unwrap();
    let missing = session(&gone, 1);
    for chat in [
        missing.clone(),
        with_override(missing.clone(), &root.path().join("also-gone")),
    ] {
        let mut error = None;
        let seen = scripted(
            vec![Ok(ServerResult::BoundSession {
                session: chat.clone(),
                ephemeral: false,
            })],
            async |client| {
                error = turn::select_session(
                    client,
                    &paths,
                    SessionSelection::Existing(chat.id),
                    &setup,
                    true,
                    &mut Vec::new(),
                )
                .await
                .err();
            },
        )
        .await;
        assert!(
            matches!(
                &error,
                Some(RuntimeError::MissingStoredDirectory { session_id, cwd })
                    if *session_id == chat.id && Path::new(cwd) == gone
            ),
            "{error:?}"
        );
        assert_eq!(seen.len(), 1, "nothing follows the bind: {seen:?}");
    }

    let continued = with_override(missing.clone(), &elsewhere);
    assert_eq!(
        turn::directory(&continued),
        turn::Directory::Override(elsewhere.to_str().unwrap())
    );
    for (chat, ephemeral) in [(continued, false), (missing, true)] {
        let seen = scripted(
            vec![
                Ok(ServerResult::BoundSession {
                    session: chat.clone(),
                    ephemeral,
                }),
                no_tools(&chat),
            ],
            async |client| {
                let selected = turn::select_session(
                    client,
                    &paths,
                    SessionSelection::Existing(chat.id),
                    &PreparedSetup::default(),
                    true,
                    &mut Vec::new(),
                )
                .await
                .unwrap();
                assert_eq!(selected, self::selected(chat.clone(), ephemeral));
            },
        )
        .await;
        assert_eq!(seen.len(), 2, "{seen:?}");
    }
}

/// Once the stored directory exists again, the override an earlier
/// "Continue in" left is cleared, with those of the agent chats that share
/// it, before the flags change the chat, which is returned as the clear
/// left it.
#[tokio::test]
async fn an_override_the_stored_directory_no_longer_needs_is_cleared_first() {
    let root = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(root.path(), root.path().join("config")).unwrap();
    let chat = with_override(session(root.path(), 1), &root.path().join("elsewhere"));
    assert_eq!(
        turn::directory(&chat),
        turn::Directory::Stored {
            stale_override: true
        }
    );
    let mut cleared = chat.clone();
    cleared.metadata_revision = 2;
    cleared.binding.as_mut().unwrap().cwd_override = None;
    let mut renamed = cleared.clone();
    renamed.name = "Foo".into();
    renamed.metadata_revision = 3;
    let receipt = |result| {
        Ok(ServerResult::Command(Box::new(CommandOutcome {
            command_id: CommandId::new(),
            first_event: 1,
            last_event: 1,
            result,
        })))
    };
    let replies = vec![
        Ok(ServerResult::BoundSession {
            session: chat.clone(),
            ephemeral: false,
        }),
        receipt(CommandResult::EnvironmentBound {
            session: cleared.clone(),
            descendants: Vec::new(),
            live_run: false,
        }),
        no_tools(&cleared),
        Ok(ServerResult::Session(cleared.clone())),
        receipt(CommandResult::Session(renamed)),
    ];
    let setup = PreparedSetup {
        name: Some("Foo".into()),
        ..PreparedSetup::default()
    };
    let seen = scripted(replies, async |client| {
        let selected = turn::select_session(
            client,
            &paths,
            SessionSelection::Existing(chat.id),
            &setup,
            true,
            &mut Vec::new(),
        )
        .await
        .unwrap();
        assert_eq!(selected, self::selected(cleared.clone(), false));
    })
    .await;
    let [
        ClientAction::BindSession { .. },
        ClientAction::SessionEnvironment(clear),
        ClientAction::GetChatTools { .. },
        ClientAction::GetSession { .. },
        ClientAction::Execute(rename),
    ] = &seen[..]
    else {
        panic!("expected a bind, a clear, two reads and a rename, got {seen:?}");
    };
    assert_eq!(
        clear.command,
        Command::SetSessionCwdOverride {
            session_id: chat.id,
            expected_revision: 1,
            cwd: None,
            descendants: true,
        }
    );
    assert!(matches!(
        &rename.command,
        Command::RenameSession { expected_revision: 2, name, .. } if name == "Foo"
    ));
}

/// A new chat is created with the flags' tool selection, in the one command
/// that creates it, so it never runs without it and needs no read or write
/// for it.
#[tokio::test]
async fn a_new_chat_is_created_with_the_tool_flags() {
    let here = tempfile::tempdir().unwrap();
    let flags = ToolFlags {
        tools: Some(vec!["read".into()]),
        ..ToolFlags::default()
    };
    let setup = PreparedSetup {
        tools: Some(flags.clone()),
        ..PreparedSetup::default()
    };
    let created = session(here.path(), 1);
    let replies = vec![Ok(ServerResult::Command(Box::new(CommandOutcome {
        command_id: CommandId::new(),
        first_event: 1,
        last_event: 1,
        result: CommandResult::Session(created.clone()),
    })))];
    let seen = scripted(replies, async |client| {
        let paths = RuntimePaths::new(here.path(), here.path().join("config")).unwrap();
        let chosen = turn::select_session(
            client,
            &paths,
            SessionSelection::New {
                cwd: here.path().to_owned(),
                ephemeral: true,
            },
            &setup,
            true,
            &mut Vec::new(),
        )
        .await
        .unwrap();
        assert_eq!(chosen, selected(created.clone(), true));
    })
    .await;
    let [ClientAction::OpenEphemeral { request, .. }] = &seen[..] else {
        panic!("expected only the creation, got {seen:?}");
    };
    assert!(
        matches!(&request.command, Command::CreateSession { tools: Some(tools), .. } if *tools == flags),
        "{:?}",
        request.command
    );
}

/// A new chat the process opens first gets the flags' name in the command
/// that creates it, so no rename follows; a later new chat gets none.
#[tokio::test]
async fn a_new_first_chat_is_created_with_the_flags_name() {
    let here = tempfile::tempdir().unwrap();
    let setup = PreparedSetup {
        name: Some("Refactor auth".into()),
        ..PreparedSetup::default()
    };
    for (first, expected) in [(true, "Refactor auth"), (false, "")] {
        let mut created = session(here.path(), 1);
        created.name = expected.into();
        let replies = vec![Ok(ServerResult::Command(Box::new(CommandOutcome {
            command_id: CommandId::new(),
            first_event: 1,
            last_event: 1,
            result: CommandResult::Session(created.clone()),
        })))];
        let seen = scripted(replies, async |client| {
            let paths = RuntimePaths::new(here.path(), here.path().join("config")).unwrap();
            let chosen = turn::select_session(
                client,
                &paths,
                SessionSelection::New {
                    cwd: here.path().to_owned(),
                    ephemeral: true,
                },
                &setup,
                first,
                &mut Vec::new(),
            )
            .await
            .unwrap();
            assert_eq!(chosen, selected(created.clone(), true));
        })
        .await;
        let [ClientAction::OpenEphemeral { request, .. }] = &seen[..] else {
            panic!("expected only the creation, got {seen:?}");
        };
        assert!(
            matches!(&request.command, Command::CreateSession { name, .. } if name == expected),
            "{:?}",
            request.command
        );
    }
}

/// A new saved chat's prepared selection holds one creation command, with
/// the flags' tool selection and the first chat's name, so a client that
/// selects it again after the daemon went away sends the same command,
/// which a daemon that took it answers from its receipt.
#[tokio::test]
async fn a_prepared_new_chat_is_created_by_one_command_with_the_tool_flags_and_name() {
    let here = tempfile::Builder::new()
        .prefix("quip-turn-")
        .tempdir_in("/tmp")
        .unwrap();
    // The environment the command captures is saved in a private state
    // directory.
    let state = here.path().join("state");
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&state)
        .unwrap();
    let paths = RuntimePaths::new(&state, here.path().join("config")).unwrap();
    let flags = ToolFlags {
        tools: Some(vec!["read".into()]),
        ..ToolFlags::default()
    };
    let setup = PreparedSetup {
        tools: Some(flags.clone()),
        name: Some("Refactor auth".into()),
        ..PreparedSetup::default()
    };
    let selection = turn::PreparedSelection::new(
        &paths,
        SessionSelection::New {
            cwd: here.path().to_owned(),
            ephemeral: false,
        },
        &setup,
        true,
    )
    .unwrap();
    let mut created = session(here.path(), 1);
    created.name = "Refactor auth".into();
    let mut commands = Vec::new();
    for _ in 0..2 {
        let replies = vec![Ok(ServerResult::Command(Box::new(CommandOutcome {
            command_id: CommandId::new(),
            first_event: 1,
            last_event: 1,
            result: CommandResult::Session(created.clone()),
        })))];
        let seen = scripted(replies, async |client| {
            let mut warnings = Vec::new();
            let chosen =
                turn::select_prepared(client, &paths, &selection, &setup, true, &mut warnings)
                    .await
                    .unwrap();
            assert_eq!(chosen, selected(created.clone(), false));
            assert!(warnings.is_empty(), "{warnings:?}");
        })
        .await;
        // The chat this call created needs no tool read, write or rename.
        let [ClientAction::Execute(request)] = &seen[..] else {
            panic!("expected only the creation, got {seen:?}");
        };
        commands.push(request.clone());
    }
    assert_eq!(commands[0], commands[1]);
    assert!(
        matches!(
            &commands[0].command,
            Command::CreateSession { tools: Some(tools), name, environment: Some(_), .. }
                if *tools == flags && name == "Refactor auth"
        ),
        "{:?}",
        commands[0].command
    );
}

/// An existing chat opened without tool flags keeps its saved selection,
/// and the selection comes back as a warning for the client to show.
#[tokio::test]
async fn an_existing_chat_keeps_its_saved_selection_with_a_warning() {
    let chat = session(Path::new("/"), 1);
    let saved = ToolFlags {
        no_tools: Some(NoTools::All),
        ..ToolFlags::default()
    };
    let replies = vec![
        Ok(ServerResult::BoundSession {
            session: chat.clone(),
            ephemeral: false,
        }),
        tools(&chat, saved),
    ];
    let mut warnings = Vec::new();
    scripted(replies, async |client| {
        let paths = RuntimePaths::new(Path::new("/tmp"), Path::new("/tmp/config")).unwrap();
        turn::select_session(
            client,
            &paths,
            SessionSelection::Existing(chat.id),
            &PreparedSetup::default(),
            true,
            &mut warnings,
        )
        .await
        .unwrap();
    })
    .await;
    assert_eq!(
        warnings,
        [Diagnostic::warning(format!(
            "This chat keeps its saved tool selection: --no-tools. Run quip session tools {} --reset to clear it.",
            chat.id
        ))]
    );
}

fn blob(text: &str) -> BlobRef {
    BlobRef {
        sha256: "0".repeat(64),
        byte_length: text.len() as u64,
        media_type: "text/plain".into(),
    }
}

fn chunk(source: &BlobRef, offset: u64, bytes: &[u8]) -> Reply {
    Ok(ServerResult::BlobChunk {
        reference: source.clone(),
        offset,
        bytes: bytes.to_vec(),
    })
}

#[tokio::test]
async fn a_text_blob_is_read_in_order_across_a_split_character() {
    let text = "naïve λ";
    let source = blob(text);
    let bytes = text.as_bytes();
    // The first chunk ends inside the two-byte "ï".
    let replies = vec![
        chunk(&source, 0, &bytes[..3]),
        chunk(&source, 3, &bytes[3..]),
    ];
    let mut read = None;
    let seen = scripted(replies, async |client| {
        read = Some(turn::read_text_blob(client, &source).await.unwrap());
    })
    .await;
    assert_eq!(read.as_deref(), Some(text));
    let offsets: Vec<u64> = seen
        .iter()
        .map(|action| match action {
            ClientAction::ReadBlob {
                reference,
                offset,
                length,
            } if *reference == source && *length == MAX_BLOB_CHUNK_BYTES => *offset,
            other => panic!("unexpected request {other:?}"),
        })
        .collect();
    assert_eq!(offsets, [0, 3]);
}

#[tokio::test]
async fn a_blob_chunk_at_the_wrong_offset_or_past_the_end_is_refused() {
    let source = blob("hello");
    for reply in [chunk(&source, 1, b"ello"), chunk(&source, 0, b"hello!")] {
        let mut error = None;
        scripted(vec![reply], async |client| {
            error = turn::read_text_blob(client, &source).await.err();
        })
        .await;
        assert!(
            matches!(&error, Some(RuntimeError::State(message)) if message == "daemon returned an invalid assistant-output chunk"),
            "{error:?}"
        );
    }
}
