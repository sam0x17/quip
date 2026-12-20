#![cfg(feature = "client")]
//! The requests `chat_setup` makes, against a scripted daemon: which reads
//! it needs, that it rereads and retries a write once after another
//! client's change, but not twice, when replacing or keeping a chat's
//! saved tool selection warns, what a model scope reads and writes, and
//! the project trust decisions `--approve` and `--no-approve` save.

use quip_runtime::{
    Client, RuntimeError, RuntimePaths,
    chat_setup::{
        self, ChatOrigin, ChatSetup, Diagnostic, ModelChoice, ModelRequest, ModelScope,
        PreparedSetup,
    },
};
use quip_types::*;
use std::time::Duration;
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
        .prefix("quip-setup-")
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

fn state(session_id: SessionId, revision: Revision) -> ChatModelState {
    ChatModelState {
        turn_preferences: None,
        session_id,
        preferences: ChatModelPreferences {
            revision,
            ..ChatModelPreferences::default()
        },
        models: vec![ChatModel {
            id: "primary".into(),
            name: "primary".into(),
            provider: "OpenAI-compatible".into(),
            thinking_levels: vec![ReasoningLevel::Off, ReasoningLevel::High],
            ..ChatModel::default()
        }],
        display: DisplayProfile {
            model: "primary".into(),
            thinking: "high".into(),
            context_tokens: 65_536,
            automatic_compaction: true,
            context_policy: None,
        },
        context_limit: 65_536,
        context_choices: vec![65_536],
        context_reason: String::new(),
        context_hint: String::new(),
        context_conservative: false,
        default_thinking: Some(ReasoningLevel::High),
        thinking_default: Some("high".into()),
        switch_thinking: Default::default(),
        switch_effort: Default::default(),
        providers: Vec::new(),
    }
}

/// [`chat_setup::apply`], returning the warnings it reported.
async fn apply(
    client: &mut Client,
    session_id: SessionId,
    setup: &PreparedSetup,
    apply_name: bool,
    origin: ChatOrigin,
) -> Result<Vec<Diagnostic>, RuntimeError> {
    let mut warnings = Vec::new();
    chat_setup::apply(client, session_id, setup, apply_name, origin, &mut warnings).await?;
    Ok(warnings)
}

fn conflict() -> Reply {
    Err(ProtocolError::new(
        ErrorCode::Conflict,
        "chat model settings changed",
    ))
}

fn off() -> PreparedSetup {
    PreparedSetup {
        initial_id: None,
        models: ModelChoice {
            model: None,
            thinking: Some(ThinkingLevel::Off),
            scope: None,
        },
        name: None,
        tools: None,
        approve: None,
    }
}

#[tokio::test]
async fn a_thinking_flag_alone_needs_no_catalog() {
    let seen = scripted(Vec::new(), async |client| {
        let setup = ChatSetup {
            models: ModelRequest {
                thinking: Some(ThinkingLevel::High),
                ..ModelRequest::default()
            },
            name: None,
            tools: None,
            approve: None,
        };
        let (prepared, diagnostics) = chat_setup::prepare(client, &setup).await.unwrap();
        assert!(diagnostics.is_empty());
        assert_eq!(prepared.models.thinking, Some(ThinkingLevel::High));
    })
    .await;
    assert!(seen.is_empty());
}

#[tokio::test]
async fn a_conflicting_write_is_reread_and_retried_once() {
    let id = SessionId::new();
    let seen = scripted(
        vec![
            Ok(ServerResult::ChatModels(state(id, 4))),
            conflict(),
            Ok(ServerResult::ChatModels(state(id, 5))),
            Ok(ServerResult::ChatModels(state(id, 6))),
        ],
        // A chat this process created already has the setup's tool flags.
        async |client| {
            let warnings = apply(client, id, &off(), false, ChatOrigin::Created)
                .await
                .unwrap();
            assert!(warnings.is_empty());
        },
    )
    .await;
    let writes: Vec<Revision> = seen
        .iter()
        .filter_map(|action| match action {
            ClientAction::SetChatModels(update) => {
                assert_eq!(
                    update.change,
                    ChatModelChange::Thinking(ReasoningLevel::Off)
                );
                Some(update.expected_revision)
            }
            ClientAction::GetChatModels { session_id } => {
                assert_eq!(*session_id, id);
                None
            }
            other => panic!("unexpected request {other:?}"),
        })
        .collect();
    assert_eq!(writes, [4, 5]);
}

#[tokio::test]
async fn a_second_conflict_is_reported() {
    let id = SessionId::new();
    let seen = scripted(
        vec![
            Ok(ServerResult::ChatModels(state(id, 4))),
            conflict(),
            Ok(ServerResult::ChatModels(state(id, 5))),
            conflict(),
        ],
        async |client| {
            let error = apply(client, id, &off(), false, ChatOrigin::Created)
                .await
                .unwrap_err();
            assert!(
                matches!(&error, RuntimeError::Remote(error) if error.code == ErrorCode::Conflict),
                "{error}"
            );
        },
    )
    .await;
    assert_eq!(seen.len(), 4);
}

fn tool_flags(tools: Option<&[&str]>, exclude: &[&str]) -> ToolFlags {
    let strings = |entries: &[&str]| entries.iter().map(|entry| (*entry).to_owned()).collect();
    ToolFlags {
        tools: tools.map(strings),
        exclude: strings(exclude),
        ..ToolFlags::default()
    }
}

fn saved_tools(session_id: SessionId, revision: Revision, flags: ToolFlags) -> Reply {
    Ok(ServerResult::ChatTools(ChatToolsState {
        session_id,
        record: ToolFlagRecord { revision, flags },
        ancestors: Vec::new(),
    }))
}

fn tools_receipt(revision: Revision, flags: ToolFlags) -> Reply {
    Ok(ServerResult::Command(Box::new(CommandOutcome {
        command_id: CommandId::new(),
        first_event: 1,
        last_event: 1,
        result: CommandResult::ChatTools(ToolFlagRecord { revision, flags }),
    })))
}

fn tools_setup(tools: Option<ToolFlags>) -> PreparedSetup {
    PreparedSetup {
        tools,
        ..PreparedSetup::default()
    }
}

/// The tool selection writes `seen` holds, as (expected revision, flags).
fn tool_writes(seen: &[ClientAction], id: SessionId) -> Vec<(Revision, ToolFlags)> {
    seen.iter()
        .filter_map(|action| match action {
            ClientAction::Execute(request) => match &request.command {
                Command::SetChatTools {
                    session_id,
                    expected_revision,
                    flags,
                } if *session_id == id => Some((*expected_revision, flags.clone())),
                other => panic!("unexpected command {other:?}"),
            },
            ClientAction::GetChatTools { session_id } => {
                assert_eq!(*session_id, id);
                None
            }
            other => panic!("unexpected request {other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn tool_flags_replace_a_different_saved_selection_and_say_so() {
    let id = SessionId::new();
    let saved = ToolFlags {
        no_tools: Some(NoTools::All),
        ..ToolFlags::default()
    };
    let flags = tool_flags(None, &["bash"]);
    let mut warnings = Vec::new();
    let seen = scripted(
        vec![saved_tools(id, 2, saved), tools_receipt(3, flags.clone())],
        async |client| {
            warnings = apply(
                client,
                id,
                &tools_setup(Some(flags.clone())),
                false,
                ChatOrigin::Existing,
            )
            .await
            .unwrap();
        },
    )
    .await;
    assert_eq!(tool_writes(&seen, id), [(2, flags)]);
    assert_eq!(
        warnings,
        [Diagnostic::warning(
            "Saved tool selection for this chat replaced: --no-tools \u{2192} --exclude-tools bash"
        )]
    );
}

#[tokio::test]
async fn tool_flags_set_a_chat_without_a_selection_silently_and_leave_an_equal_one() {
    let id = SessionId::new();
    let flags = tool_flags(Some(&["read", "grep"]), &[]);
    let mut warnings = None;
    let seen = scripted(
        vec![
            saved_tools(id, 0, ToolFlags::default()),
            tools_receipt(1, flags.clone()),
        ],
        async |client| {
            warnings = Some(
                apply(
                    client,
                    id,
                    &tools_setup(Some(flags.clone())),
                    false,
                    ChatOrigin::Existing,
                )
                .await
                .unwrap(),
            );
        },
    )
    .await;
    assert_eq!(tool_writes(&seen, id), [(0, flags.clone())]);
    assert_eq!(warnings, Some(Vec::new()));

    // The same selection again: one read, no write and no warning.
    let seen = scripted(vec![saved_tools(id, 1, flags.clone())], async |client| {
        let warnings = apply(
            client,
            id,
            &tools_setup(Some(flags.clone())),
            true,
            ChatOrigin::Existing,
        )
        .await
        .unwrap();
        assert!(warnings.is_empty());
    })
    .await;
    assert!(tool_writes(&seen, id).is_empty());
}

#[tokio::test]
async fn without_tool_flags_a_saved_selection_is_kept_and_named() {
    let id = SessionId::new();
    let saved = tool_flags(Some(&["read"]), &["mcp__*"]);
    let mut warnings = Vec::new();
    let seen = scripted(vec![saved_tools(id, 4, saved)], async |client| {
        warnings = apply(client, id, &tools_setup(None), true, ChatOrigin::Existing)
            .await
            .unwrap();
    })
    .await;
    assert!(tool_writes(&seen, id).is_empty());
    assert_eq!(
        warnings,
        [Diagnostic::warning(format!(
            "This chat keeps its saved tool selection: --tools read --exclude-tools 'mcp__*'. \
             Run quip session tools {id} --reset to clear it."
        ))]
    );

    // A chat without a selection is read and left without a word.
    let seen = scripted(
        vec![saved_tools(id, 0, ToolFlags::default())],
        async |client| {
            let warnings = apply(client, id, &tools_setup(None), true, ChatOrigin::Existing)
                .await
                .unwrap();
            assert!(warnings.is_empty());
        },
    )
    .await;
    assert_eq!(seen.len(), 1);
}

/// Flags that clear a saved selection replace it like any other, so the
/// selection the chat loses is named.
#[tokio::test]
async fn flags_that_select_every_tool_still_replace_a_saved_selection() {
    let id = SessionId::new();
    let saved = ToolFlags {
        no_mcp: true,
        ..ToolFlags::default()
    };
    let mut warnings = Vec::new();
    let seen = scripted(
        vec![
            saved_tools(id, 5, saved),
            tools_receipt(6, ToolFlags::default()),
        ],
        async |client| {
            warnings = apply(
                client,
                id,
                &tools_setup(Some(ToolFlags::default())),
                false,
                ChatOrigin::Existing,
            )
            .await
            .unwrap();
        },
    )
    .await;
    assert_eq!(tool_writes(&seen, id), [(5, ToolFlags::default())]);
    assert_eq!(
        warnings,
        [Diagnostic::warning(
            "Saved tool selection for this chat replaced: --no-mcp \u{2192} no tool flags"
        )]
    );
}

#[tokio::test]
async fn a_conflicting_tool_write_is_reread_and_retried_once_then_reported() {
    let id = SessionId::new();
    let flags = tool_flags(Some(&["read"]), &[]);
    let other = ToolFlags {
        no_tools: Some(NoTools::Builtin),
        ..ToolFlags::default()
    };
    let changed = || {
        Err(ProtocolError::new(
            ErrorCode::Conflict,
            "chat tool settings changed",
        ))
    };
    let mut warnings = Vec::new();
    let seen = scripted(
        vec![
            saved_tools(id, 0, ToolFlags::default()),
            changed(),
            saved_tools(id, 1, other.clone()),
            tools_receipt(2, flags.clone()),
        ],
        async |client| {
            warnings = apply(
                client,
                id,
                &tools_setup(Some(flags.clone())),
                false,
                ChatOrigin::Existing,
            )
            .await
            .unwrap();
        },
    )
    .await;
    assert_eq!(
        tool_writes(&seen, id),
        [(0, flags.clone()), (1, flags.clone())]
    );
    // The warning names the selection the write replaced, which the reread
    // found.
    assert_eq!(
        warnings,
        [Diagnostic::warning(
            "Saved tool selection for this chat replaced: --no-builtin-tools \u{2192} --tools read"
        )]
    );

    let seen = scripted(
        vec![
            saved_tools(id, 0, ToolFlags::default()),
            changed(),
            saved_tools(id, 1, other),
            changed(),
        ],
        async |client| {
            let error = apply(
                client,
                id,
                &tools_setup(Some(flags.clone())),
                false,
                ChatOrigin::Existing,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(&error, RuntimeError::Remote(error) if error.code == ErrorCode::Conflict),
                "{error}"
            );
        },
    )
    .await;
    assert_eq!(seen.len(), 4);
}

/// The selection comes before the model, so a refused model change never
/// leaves the chat with wider tools than the flags ask for; and a chat the
/// process created with the flags is neither read nor written for them.
#[tokio::test]
async fn the_tool_selection_applies_before_the_model_and_not_to_a_created_chat() {
    let id = SessionId::new();
    let flags = tool_flags(None, &["bash"]);
    let setup = PreparedSetup {
        tools: Some(flags.clone()),
        ..off()
    };
    let seen = scripted(
        vec![
            saved_tools(id, 0, ToolFlags::default()),
            tools_receipt(1, flags.clone()),
            Ok(ServerResult::ChatModels(state(id, 4))),
            Ok(ServerResult::ChatModels(state(id, 5))),
        ],
        async |client| {
            apply(client, id, &setup, false, ChatOrigin::Existing)
                .await
                .unwrap();
        },
    )
    .await;
    assert!(
        matches!(
            &seen[..],
            [
                ClientAction::GetChatTools { .. },
                ClientAction::Execute(_),
                ClientAction::GetChatModels { .. },
                ClientAction::SetChatModels(_),
            ]
        ),
        "{seen:?}"
    );

    let seen = scripted(
        vec![
            Ok(ServerResult::ChatModels(state(id, 4))),
            Ok(ServerResult::ChatModels(state(id, 5))),
        ],
        async |client| {
            apply(client, id, &setup, false, ChatOrigin::Created)
                .await
                .unwrap();
        },
    )
    .await;
    assert!(
        matches!(
            &seen[..],
            [
                ClientAction::GetChatModels { .. },
                ClientAction::SetChatModels(_)
            ]
        ),
        "{seen:?}"
    );
}

/// The warning for a selection already replaced stays with the caller when
/// a later step fails, whether the daemon refuses it or the connection
/// closes, so the client shows it with the error.
#[tokio::test]
async fn a_replacement_warning_survives_a_later_failure() {
    let id = SessionId::new();
    let saved = tool_flags(None, &["foo"]);
    let flags = ToolFlags {
        no_tools: Some(NoTools::All),
        ..ToolFlags::default()
    };
    let setup = PreparedSetup {
        tools: Some(flags.clone()),
        ..off()
    };
    let replaced = [Diagnostic::warning(
        "Saved tool selection for this chat replaced: --exclude-tools foo \u{2192} --no-tools",
    )];
    let refused = Err(ProtocolError::new(
        ErrorCode::InvalidRequest,
        "fixture refusal",
    ));
    for refusal in [Some(refused), None] {
        let mut replies = vec![
            saved_tools(id, 1, saved.clone()),
            tools_receipt(2, flags.clone()),
            Ok(ServerResult::ChatModels(state(id, 4))),
        ];
        // Without a refusal, the daemon closes the connection instead of
        // answering the model change.
        let refuses = refusal.is_some();
        replies.extend(refusal);
        let mut warnings = Vec::new();
        scripted(replies, async |client| {
            let error = chat_setup::apply(
                client,
                id,
                &setup,
                false,
                ChatOrigin::Existing,
                &mut warnings,
            )
            .await
            .unwrap_err();
            assert_eq!(
                matches!(&error, RuntimeError::Remote(error) if error.code == ErrorCode::InvalidRequest),
                refuses,
                "{error}"
            );
        })
        .await;
        assert_eq!(warnings, replaced);
    }
}

/// A replacement whose reply never comes may have been made, and a caller
/// that selects the chat again then finds the new selection saved and
/// nothing to replace, so the warning stays with the error. One the daemon
/// refuses made no change and has no warning.
#[tokio::test]
async fn a_replacement_without_a_reply_keeps_its_warning_and_a_refused_one_has_none() {
    let id = SessionId::new();
    let saved = tool_flags(None, &["foo"]);
    let flags = ToolFlags {
        no_tools: Some(NoTools::All),
        ..ToolFlags::default()
    };
    let setup = tools_setup(Some(flags));
    let replaced = vec![Diagnostic::warning(
        "Saved tool selection for this chat replaced: --exclude-tools foo \u{2192} --no-tools",
    )];
    for refused in [false, true] {
        let mut replies = vec![saved_tools(id, 1, saved.clone())];
        // Without a refusal, the daemon closes the connection instead of
        // answering the write.
        if refused {
            replies.push(Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "fixture refusal",
            )));
        }
        let mut warnings = Vec::new();
        scripted(replies, async |client| {
            let error = chat_setup::apply(
                client,
                id,
                &setup,
                false,
                ChatOrigin::Existing,
                &mut warnings,
            )
            .await
            .unwrap_err();
            assert_eq!(
                matches!(&error, RuntimeError::Remote(error) if error.code == ErrorCode::InvalidRequest),
                refused,
                "{error}"
            );
        })
        .await;
        let expected = if refused {
            Vec::new()
        } else {
            replaced.clone()
        };
        assert_eq!(warnings, expected, "refused: {refused}");
    }
}

const UNKNOWN_FIELD: &str = "serialization error: unknown field `future_field`";

/// The daemon's refusal to read a selection it cannot decode.
fn unreadable() -> Reply {
    Err(ProtocolError::new(ErrorCode::Internal, UNKNOWN_FIELD))
}

fn chat(id: SessionId, parent: Option<SessionId>) -> Reply {
    let branch = BranchId::new();
    Ok(ServerResult::Session(Session {
        id,
        root_id: parent.unwrap_or(id),
        parent_id: parent,
        copied_from: None,
        cwd: "/".into(),
        name: "chat".into(),
        environment: None,
        active_branch: branch,
        metadata_revision: 1,
        created_at: 1,
        updated_at: 1,
        archived: false,
        binding: None,
    }))
}

/// A selection the daemon cannot read, the chat's own or an ancestor's,
/// is named with the chat whose selection to clear. Without tool flags that
/// is a warning, and the model flags still apply.
#[tokio::test]
async fn without_tool_flags_an_unreadable_selection_is_named_and_the_rest_applies() {
    let root = SessionId::new();
    let child = SessionId::new();
    let mut warnings = Vec::new();
    let seen = scripted(
        vec![
            unreadable(),
            chat(root, None),
            unreadable(),
            Ok(ServerResult::ChatModels(state(root, 4))),
            Ok(ServerResult::ChatModels(state(root, 5))),
        ],
        async |client| {
            warnings = apply(client, root, &off(), false, ChatOrigin::Existing)
                .await
                .unwrap();
        },
    )
    .await;
    assert!(
        matches!(
            &seen[..],
            [
                ClientAction::GetChatTools { .. },
                ClientAction::GetSession { .. },
                ClientAction::GetChatTools { .. },
                ClientAction::GetChatModels { .. },
                ClientAction::SetChatModels(_),
            ]
        ),
        "{seen:?}"
    );
    assert_eq!(
        warnings,
        [Diagnostic::warning(format!(
            "This chat's tool selection cannot be read: {UNKNOWN_FIELD}. \
             Clear it with quip session tools {root} --reset."
        ))]
    );

    // Below a chat whose selection cannot be read, that chat is named.
    let seen = scripted(
        vec![
            unreadable(),
            chat(child, Some(root)),
            unreadable(),
            chat(root, None),
            unreadable(),
        ],
        async |client| {
            warnings = apply(
                client,
                child,
                &tools_setup(None),
                true,
                ChatOrigin::Existing,
            )
            .await
            .unwrap();
        },
    )
    .await;
    assert!(
        matches!(
            &seen[..],
            [
                ClientAction::GetChatTools { session_id: a },
                ClientAction::GetSession { session_id: b },
                ClientAction::GetChatTools { session_id: c },
                ClientAction::GetSession { session_id: d },
                ClientAction::GetChatTools { session_id: e },
            ] if *a == child && *b == child && *c == root && *d == root && *e == root
        ),
        "{seen:?}"
    );
    assert_eq!(
        warnings,
        [Diagnostic::warning(format!(
            "The tool selection of chat {root}, above this one, cannot be read: {UNKNOWN_FIELD}. \
             Clear it with quip session tools {root} --reset."
        ))]
    );
}

/// Flags that select every tool clear a chat's own selection that cannot be
/// read, under a revision no record holds, and say they replaced it.
#[tokio::test]
async fn flags_that_select_every_tool_clear_an_unreadable_selection() {
    let id = SessionId::new();
    let mut warnings = Vec::new();
    let seen = scripted(
        vec![
            unreadable(),
            chat(id, None),
            unreadable(),
            tools_receipt(8, ToolFlags::default()),
        ],
        async |client| {
            warnings = apply(
                client,
                id,
                &tools_setup(Some(ToolFlags::default())),
                false,
                ChatOrigin::Existing,
            )
            .await
            .unwrap();
        },
    )
    .await;
    let writes: Vec<_> = seen
        .iter()
        .filter_map(|action| match action {
            ClientAction::Execute(request) => Some(request.command.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        writes,
        [Command::SetChatTools {
            session_id: id,
            expected_revision: Revision::MAX,
            flags: ToolFlags::default(),
        }]
    );
    assert_eq!(
        warnings,
        [Diagnostic::warning(
            "Saved tool selection for this chat replaced: a selection this build cannot read \u{2192} no tool flags"
        )]
    );
}

/// Tool flags cannot apply to a selection that cannot be read: the error
/// names the chat whose selection to clear, and nothing is written. Flags
/// that select every tool do not clear an ancestor's selection either.
#[tokio::test]
async fn tool_flags_on_an_unreadable_selection_name_the_chat_to_clear() {
    let root = SessionId::new();
    let child = SessionId::new();
    for (session_id, flags, replies, owner) in [
        (
            root,
            tool_flags(Some(&["read"]), &[]),
            vec![unreadable(), chat(root, None), unreadable()],
            root,
        ),
        (
            child,
            ToolFlags::default(),
            vec![
                unreadable(),
                chat(child, Some(root)),
                unreadable(),
                chat(root, None),
                unreadable(),
            ],
            root,
        ),
    ] {
        let count = replies.len();
        let mut warnings = Vec::new();
        let seen = scripted(replies, async |client| {
            let error = chat_setup::apply(
                client,
                session_id,
                &tools_setup(Some(flags.clone())),
                false,
                ChatOrigin::Existing,
                &mut warnings,
            )
            .await
            .unwrap_err();
            let RuntimeError::Remote(error) = error else {
                panic!("expected the daemon's reason, got {error}");
            };
            assert_eq!(error.code, ErrorCode::Internal);
            assert_eq!(
                error.message,
                chat_setup::unreadable_tools_message(session_id, owner, UNKNOWN_FIELD)
            );
        })
        .await;
        assert_eq!(seen.len(), count, "{seen:?}");
        assert!(warnings.is_empty(), "{warnings:?}");
    }
    assert_eq!(
        chat_setup::unreadable_tools_message(child, root, UNKNOWN_FIELD),
        format!(
            "the tool selection of chat {root}, above this one, cannot be read: {UNKNOWN_FIELD}. \
             Clear it with quip session tools {root} --reset."
        )
    );
}

#[test]
fn resolving_a_setup_refuses_invalid_tool_flags_without_the_daemon() {
    let setup = ChatSetup {
        tools: Some(tool_flags(Some(&["read", "+grep"]), &[])),
        ..ChatSetup::default()
    };
    let (prepared, diagnostics) = chat_setup::resolve(&setup, &ChatModelCatalog::default());
    assert_eq!(
        diagnostics,
        [Diagnostic::error(
            "tools: tool names cannot be mixed with +name or -name entries"
        )]
    );
    assert_eq!(prepared.tools, setup.tools);
    let valid = ChatSetup {
        tools: Some(tool_flags(Some(&["-bash"]), &["mcp__*"])),
        ..ChatSetup::default()
    };
    let (prepared, diagnostics) = chat_setup::resolve(&valid, &ChatModelCatalog::default());
    assert!(diagnostics.is_empty());
    assert_eq!(prepared.tools, valid.tools);
}

fn session_on(id: SessionId, branch: BranchId) -> Reply {
    Ok(ServerResult::Session(Session {
        id,
        root_id: id,
        parent_id: None,
        copied_from: None,
        cwd: "/tmp".into(),
        name: String::new(),
        environment: None,
        active_branch: branch,
        metadata_revision: 1,
        created_at: 1,
        updated_at: 1,
        archived: false,
        binding: None,
    }))
}

fn branch(id: SessionId, branch: BranchId, head: Option<NodeId>) -> Reply {
    Ok(ServerResult::Branch(Branch {
        id: branch,
        session_id: id,
        head,
        context_revision: 1,
    }))
}

/// `--models` reads the catalog with its default model, and gives each
/// chat its scope in one batch. Only a chat without history also starts on
/// a scoped model, so the setup reads the chat's branch first.
#[tokio::test]
async fn a_scope_reaches_each_chat_and_starts_only_one_without_history() {
    let id = SessionId::new();
    let branch_id = BranchId::new();
    let catalog = ChatModelCatalog {
        models: vec![
            ChatModel {
                id: "primary".into(),
                name: "primary".into(),
                provider: "OpenAI-compatible".into(),
                thinking_levels: vec![ReasoningLevel::Off, ReasoningLevel::High],
                ..ChatModel::default()
            },
            ChatModel {
                id: "alternate".into(),
                name: "alternate".into(),
                provider: "OpenAI-compatible".into(),
                ..ChatModel::default()
            },
        ],
        default_model: Some("primary".into()),
    };
    let mut prepared = None;
    let seen = scripted(
        vec![Ok(ServerResult::ChatModelCatalog(catalog))],
        async |client| {
            let setup = ChatSetup {
                models: ModelRequest {
                    scope: Some(vec!["alt*".into(), "primary:minimal".into(), "x".into()]),
                    ..ModelRequest::default()
                },
                ..ChatSetup::default()
            };
            let (setup, diagnostics) = chat_setup::prepare(client, &setup).await.unwrap();
            assert_eq!(
                diagnostics,
                [Diagnostic::warning("No models match pattern \"x\"")]
            );
            prepared = Some(setup);
        },
    )
    .await;
    assert!(matches!(seen[..], [ClientAction::ListChatModels]));
    let prepared = prepared.unwrap();
    let scope = ModelScope {
        models: vec!["alternate".into(), "primary".into()],
        thinking: [("primary".to_owned(), ThinkingLevel::Minimal)].into(),
        // The default model, not the first scoped one.
        start: Some("primary".into()),
    };
    assert_eq!(prepared.models.scope.as_ref(), Some(&scope));
    let scope_changes = vec![
        ChatModelChange::Scope(scope.models.clone()),
        ChatModelChange::ScopedThinking(scope.thinking.clone()),
    ];
    for (head, expected) in [
        (
            None,
            [
                scope_changes.clone(),
                vec![
                    ChatModelChange::Model("primary".into()),
                    // `minimal` clamps up to `high`.
                    ChatModelChange::Thinking(ReasoningLevel::High),
                ],
            ]
            .concat(),
        ),
        (Some(NodeId::new()), scope_changes.clone()),
    ] {
        let mut saved = state(id, 4);
        saved.preferences.thinking = Some(ReasoningLevel::Off);
        let seen = scripted(
            vec![
                session_on(id, branch_id),
                branch(id, branch_id, head),
                Ok(ServerResult::ChatModels(saved)),
                Ok(ServerResult::ChatModels(state(id, 5))),
            ],
            async |client| {
                let warnings = apply(client, id, &prepared, false, ChatOrigin::Created)
                    .await
                    .unwrap();
                assert!(warnings.is_empty());
            },
        )
        .await;
        assert!(
            matches!(seen[0], ClientAction::GetSession { session_id } if session_id == id),
            "{seen:?}"
        );
        assert!(
            matches!(seen[1], ClientAction::GetBranch { branch_id: read } if read == branch_id),
            "{seen:?}"
        );
        let ClientAction::SetChatModels(update) = &seen[3] else {
            panic!("expected one chat model write: {seen:?}");
        };
        assert_eq!(update.expected_revision, 4);
        assert_eq!(update.change, ChatModelChange::Batch(expected));
    }
}

/// An empty `--models` value reads neither the catalog nor the chat's
/// history, and clears a saved scope and its levels in one write, so Ctrl+P
/// cycles every model again.
#[tokio::test]
async fn an_empty_scope_clears_the_saved_scope_without_reading_the_catalog() {
    let id = SessionId::new();
    let setup = ChatSetup {
        models: ModelRequest {
            scope: Some(Vec::new()),
            ..ModelRequest::default()
        },
        ..ChatSetup::default()
    };
    assert!(!setup.needs_catalog());
    let (prepared, diagnostics) = chat_setup::resolve(&setup, &ChatModelCatalog::default());
    assert!(diagnostics.is_empty());
    assert_eq!(prepared.models.scope, Some(ModelScope::default()));
    let mut saved = state(id, 4);
    saved.preferences.scoped_models = vec!["primary".into()];
    saved.preferences.scoped_thinking =
        [("primary".to_owned(), ReasoningLevel::High.into())].into();
    let seen = scripted(
        vec![
            Ok(ServerResult::ChatModels(saved)),
            Ok(ServerResult::ChatModels(state(id, 5))),
        ],
        async |client| {
            let warnings = apply(client, id, &prepared, false, ChatOrigin::Created)
                .await
                .unwrap();
            assert!(warnings.is_empty());
        },
    )
    .await;
    assert!(
        matches!(seen[..], [ClientAction::GetChatModels { session_id }, ClientAction::SetChatModels(_)] if session_id == id),
        "{seen:?}"
    );
    let ClientAction::SetChatModels(update) = &seen[1] else {
        unreachable!();
    };
    assert_eq!(update.expected_revision, 4);
    assert_eq!(
        update.change,
        ChatModelChange::Batch(vec![
            ChatModelChange::Scope(Vec::new()),
            ChatModelChange::ScopedThinking(Default::default()),
        ])
    );
}

/// A root chat's trust view of `/work`, undecided, whose one new MCP server
/// gives the folder `digest`.
fn trust_view(session_id: SessionId, digest: &str) -> ProjectTrustView {
    ProjectTrustView {
        session_id,
        root: "/work".into(),
        parent: Some("/".into()),
        saved: None,
        session_grant: None,
        folder: FolderDecision {
            trusted: false,
            source: DecisionSource::Undecided,
        },
        effective_trusted: false,
        child_of: None,
        policy: DefaultProjectTrust::Ask,
        prompt: Some(TrustPromptReason::FirstSeen),
        manifest_digest: digest.into(),
        resources: vec![ProjectResourceInfo {
            id: "mcp/notes".into(),
            kind: ProjectResourceKind::McpStdio,
            name: "notes".into(),
            source: ".quip/mcp.json".into(),
            summary: "./server.sh".into(),
            state: ResourceTrustState::New,
            admitted: false,
        }],
        omitted_resources: 0,
        diagnostics: Vec::new(),
        store_problem: None,
    }
}

fn trust(view: ProjectTrustView) -> Reply {
    Ok(ServerResult::ProjectTrust(Box::new(view)))
}

fn approve(trusted: bool) -> PreparedSetup {
    PreparedSetup {
        approve: Some(trusted),
        ..PreparedSetup::default()
    }
}

/// The choice, folder and digest of each trust write in `seen`, and `read`
/// for each trust read.
fn trust_requests(seen: &[ClientAction]) -> Vec<String> {
    seen.iter()
        .map(|action| match action {
            ClientAction::GetProjectTrust { .. } => "read".to_owned(),
            ClientAction::SetProjectTrust(update) => format!(
                "{:?} {} {}",
                update.choice, update.root, update.expected_manifest_digest
            ),
            other => panic!("unexpected request {other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn approve_trusts_what_the_daemon_shows_and_reads_again_once_after_a_change() {
    let id = SessionId::new();
    let seen = scripted(
        vec![
            trust(trust_view(id, "sha256:1")),
            Err(ProtocolError::new(
                ErrorCode::Conflict,
                "project resources changed; review them again",
            )),
            trust(trust_view(id, "sha256:2")),
            trust(trust_view(id, "sha256:2")),
        ],
        async |client| {
            apply(client, id, &approve(true), false, ChatOrigin::Created)
                .await
                .unwrap();
        },
    )
    .await;
    assert_eq!(
        trust_requests(&seen),
        [
            "read",
            "TrustSession /work sha256:1",
            "read",
            "TrustSession /work sha256:2"
        ]
    );
}

#[tokio::test]
async fn no_approve_refuses_the_folder_for_the_chat_and_leaves_a_child_to_its_root() {
    let id = SessionId::new();
    let seen = scripted(
        vec![
            trust(trust_view(id, "sha256:1")),
            trust(trust_view(id, "sha256:1")),
        ],
        async |client| {
            apply(client, id, &approve(false), true, ChatOrigin::Created)
                .await
                .unwrap();
        },
    )
    .await;
    assert_eq!(
        trust_requests(&seen),
        ["read", "UntrustSession /work sha256:1"]
    );

    let child = ProjectTrustView {
        child_of: Some(SessionId::new()),
        ..trust_view(id, "sha256:1")
    };
    let seen = scripted(vec![trust(child)], async |client| {
        apply(client, id, &approve(true), false, ChatOrigin::Created)
            .await
            .unwrap();
    })
    .await;
    assert_eq!(trust_requests(&seen), ["read"]);
}

#[tokio::test]
async fn a_folder_with_nothing_to_start_or_already_untrusted_gets_no_chat_decision() {
    let id = SessionId::new();
    let empty = ProjectTrustView {
        resources: Vec::new(),
        prompt: None,
        effective_trusted: true,
        ..trust_view(id, "sha256:0")
    };
    for trusted in [true, false] {
        let seen = scripted(vec![trust(empty.clone())], async |client| {
            apply(client, id, &approve(trusted), true, ChatOrigin::Created)
                .await
                .unwrap();
        })
        .await;
        assert_eq!(trust_requests(&seen), ["read"], "approve {trusted}");
    }

    let denied = ProjectTrustView {
        saved: Some(SavedTrustDecision {
            path: "/work".into(),
            trusted: false,
            inherited: false,
        }),
        folder: FolderDecision {
            trusted: false,
            source: DecisionSource::Record {
                path: "/work".into(),
            },
        },
        prompt: None,
        ..trust_view(id, "sha256:1")
    };
    let seen = scripted(vec![trust(denied.clone())], async |client| {
        apply(client, id, &approve(false), true, ChatOrigin::Created)
            .await
            .unwrap();
    })
    .await;
    assert_eq!(trust_requests(&seen), ["read"]);
    // --approve overrides the folder's decision for the chat.
    let seen = scripted(vec![trust(denied.clone()), trust(denied)], async |client| {
        apply(client, id, &approve(true), true, ChatOrigin::Created)
            .await
            .unwrap();
    })
    .await;
    assert_eq!(
        trust_requests(&seen),
        ["read", "TrustSession /work sha256:1"]
    );
}

#[tokio::test]
async fn a_daemon_without_project_trust_has_no_notice_but_a_lost_connection_is_an_error() {
    let id = SessionId::new();
    let unread = Err(ProtocolError::new(
        ErrorCode::InvalidRequest,
        "the daemon cannot read this request",
    ));
    scripted(vec![unread], async |client| {
        assert_eq!(
            chat_setup::read_trust_notice(client, id).await.unwrap(),
            None
        );
    })
    .await;
    // The scripted daemon hangs up without answering.
    scripted(Vec::new(), async |client| {
        assert!(chat_setup::read_trust_notice(client, id).await.is_err());
    })
    .await;
    // A daemon that drains to stop refuses the read, and the refusal comes
    // back so that print mode reads the notice from the next daemon.
    let draining = Err(ProtocolError::new(
        ErrorCode::Busy,
        SHUTDOWN_ADMISSION_CLOSED,
    ));
    scripted(vec![draining], async |client| {
        let error = chat_setup::read_trust_notice(client, id).await.unwrap_err();
        assert!(quip_runtime::daemon_state::is_draining(&error), "{error}");
    })
    .await;
}

#[tokio::test]
async fn inconclusive_ancestor_lookup_does_not_blame_the_childs_selection() {
    let child = SessionId::new();
    let parent = SessionId::new();
    for code in [ErrorCode::Busy, ErrorCode::Internal] {
        let seen = scripted(
            vec![
                unreadable(),
                chat(child, Some(parent)),
                Err(ProtocolError::new(code, "journal unavailable")),
            ],
            async |client| {
                let error = apply(
                    client,
                    child,
                    &tools_setup(Some(tool_flags(Some(&["read"]), &[]))),
                    false,
                    ChatOrigin::Existing,
                )
                .await
                .unwrap_err();
                let RuntimeError::Remote(error) = error else {
                    panic!("expected remote refusal")
                };
                assert_eq!(error.message, "journal unavailable");
            },
        )
        .await;
        assert_eq!(seen.len(), 3);
    }
}

#[tokio::test]
async fn a_journal_error_cannot_trigger_a_reset() {
    let child = SessionId::new();
    for failure in [
        ProtocolError::new(ErrorCode::Internal, "journal unavailable"),
        ProtocolError::new(
            ErrorCode::Internal,
            "corrupt journal: invalid chat ancestry",
        ),
        ProtocolError::new(
            ErrorCode::Busy,
            "corrupt journal: stored record exceeds its size limit",
        ),
    ] {
        let seen = scripted(vec![Err(failure.clone())], async |client| {
            let error = apply(
                client,
                child,
                &tools_setup(Some(ToolFlags::default())),
                false,
                ChatOrigin::Existing,
            )
            .await
            .unwrap_err();
            assert!(matches!(error, RuntimeError::Remote(reason) if reason == failure));
        })
        .await;
        assert_eq!(seen.len(), 1);
    }
}

#[tokio::test]
async fn a_repaired_parent_does_not_prompt_a_reset_of_a_restrictive_child() {
    let root = SessionId::new();
    let child = SessionId::new();
    for flags in [None, Some(ToolFlags::default())] {
        let seen = scripted(
            vec![
                unreadable(),
                chat(child, Some(root)),
                saved_tools(root, 8, ToolFlags::default()),
                saved_tools(child, 3, tool_flags(Some(&["read"]), &[])),
            ],
            async |client| {
                let error = apply(
                    client,
                    child,
                    &tools_setup(flags.clone()),
                    false,
                    ChatOrigin::Existing,
                )
                .await
                .unwrap_err();
                let RuntimeError::Remote(error) = error else {
                    panic!("expected conflict");
                };
                assert_eq!(error.code, ErrorCode::Conflict);
                assert!(!error.message.contains("--reset"));
            },
        )
        .await;
        assert!(
            matches!(seen.last(), Some(ClientAction::GetChatTools { session_id }) if *session_id == child)
        );
        assert!(
            !seen
                .iter()
                .any(|action| matches!(action, ClientAction::Execute(_)))
        );
    }
}

#[tokio::test]
async fn a_concurrent_repair_during_reset_keeps_the_new_selection() {
    let id = SessionId::new();
    let seen = scripted(
        vec![unreadable(), chat(id, None), unreadable(), conflict()],
        async |client| {
            let error = apply(
                client,
                id,
                &tools_setup(Some(ToolFlags::default())),
                false,
                ChatOrigin::Existing,
            )
            .await
            .unwrap_err();
            let RuntimeError::Remote(error) = error else {
                panic!("expected conflict");
            };
            assert_eq!(error.code, ErrorCode::Conflict);
            assert!(!error.message.contains("--reset"));
        },
    )
    .await;
    assert_eq!(seen.len(), 4);
    assert!(matches!(seen.last(), Some(ClientAction::Execute(_))));
}

#[tokio::test]
async fn a_healthy_chat_has_no_unreadable_ancestor() {
    let root = SessionId::new();
    let child = SessionId::new();
    for (id, replies) in [
        (root, vec![chat(root, None)]),
        (
            child,
            vec![
                chat(child, Some(root)),
                saved_tools(root, 8, ToolFlags::default()),
            ],
        ),
    ] {
        scripted(replies, async |client| {
            assert_eq!(
                chat_setup::unreadable_ancestor(client, id).await.unwrap(),
                None
            );
        })
        .await;
    }
}

#[tokio::test]
async fn a_repaired_root_cannot_trigger_reset_advice_or_a_write() {
    let root = SessionId::new();
    let child = SessionId::new();
    for id in [root, child] {
        for flags in [None, Some(ToolFlags::default())] {
            let mut replies = vec![unreadable()];
            if id == child {
                replies.extend([chat(child, Some(root)), unreadable()]);
            }
            replies.extend([
                chat(root, None),
                saved_tools(root, 8, tool_flags(Some(&["read"]), &[])),
            ]);
            let seen = scripted(replies, async |client| {
                let error = apply(
                    client,
                    id,
                    &tools_setup(flags.clone()),
                    false,
                    ChatOrigin::Existing,
                )
                .await
                .unwrap_err();
                let RuntimeError::Remote(error) = error else {
                    panic!("expected conflict");
                };
                assert_eq!(error.code, ErrorCode::Conflict);
                assert!(!error.message.contains("--reset"));
            })
            .await;
            assert!(matches!(
                seen.last(),
                Some(ClientAction::GetChatTools { session_id }) if *session_id == root
            ));
            assert!(
                !seen
                    .iter()
                    .any(|action| matches!(action, ClientAction::Execute(_)))
            );
        }
    }
}
