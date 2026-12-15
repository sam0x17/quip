use quip_store::{CommandDisposition, Store, StoreError};
use quip_types::*;

fn flags(tools: &[&str]) -> ToolFlags {
    ToolFlags {
        tools: Some(tools.iter().map(|tool| (*tool).to_owned()).collect()),
        ..ToolFlags::default()
    }
}

fn excluding(tools: &[&str]) -> ToolFlags {
    ToolFlags {
        exclude: tools.iter().map(|tool| (*tool).to_owned()).collect(),
        ..ToolFlags::default()
    }
}

fn no_tools() -> ToolFlags {
    ToolFlags {
        no_tools: Some(NoTools::All),
        ..ToolFlags::default()
    }
}

fn create_request(parent_id: Option<SessionId>, tools: Option<ToolFlags>) -> CommandRequest {
    CommandRequest::new(Command::CreateSession {
        id: SessionId::new(),
        branch_id: BranchId::new(),
        parent_id,
        cwd: "/project".into(),
        name: "Chat".into(),
        environment: Some(EnvironmentId::new()),
        tools,
    })
}

fn create(store: &mut Store, parent_id: Option<SessionId>, tools: Option<ToolFlags>) -> Session {
    let CommandResult::Session(session) = store
        .execute(&create_request(parent_id, tools), 1)
        .unwrap()
        .result
    else {
        panic!("expected a session");
    };
    session
}

fn set_request(id: SessionId, expected_revision: Revision, flags: ToolFlags) -> CommandRequest {
    CommandRequest::new(Command::SetChatTools {
        session_id: id,
        expected_revision,
        flags,
    })
}

fn set(store: &mut Store, id: SessionId, expected: Revision, flags: ToolFlags) -> ToolFlagRecord {
    let CommandResult::ChatTools(record) = store
        .execute(&set_request(id, expected, flags), 2)
        .unwrap()
        .result
    else {
        panic!("expected a tool flag record");
    };
    record
}

fn refusal(store: &mut Store, request: &CommandRequest) -> StoreError {
    store.execute(request, 3).unwrap_err()
}

fn events(store: &Store, id: SessionId) -> Vec<Event> {
    store
        .read_session_events(id, 0, 100)
        .unwrap()
        .into_iter()
        .map(|event| event.event)
        .collect()
}

fn append(store: &mut Store, session: &Session, text: &str) {
    let branch = store.get_branch(session.active_branch).unwrap();
    store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: session.id,
                branch_id: branch.id,
                expected_revision: branch.context_revision,
                id: NodeId::new(),
                payload: NodePayload::Message(Message::text(Role::User, text)),
                lease: None,
                consume_mail: None,
            }),
            1,
        )
        .unwrap();
}

fn fork(store: &mut Store, source: SessionId) -> Session {
    let session = store.get_session(source).unwrap();
    let branch = store.get_branch(session.active_branch).unwrap();
    let CommandResult::Session(copy) = store
        .execute(
            &CommandRequest::new(Command::ForkSession {
                source_session_id: source,
                expected_revision: session.metadata_revision,
                expected_context_revision: branch.context_revision,
                target: SessionForkTarget::ActiveLeaf,
                id: SessionId::new(),
                branch_id: BranchId::new(),
                cwd: None,
                environment: None,
            }),
            4,
        )
        .unwrap()
        .result
    else {
        panic!("expected the copy");
    };
    copy
}

#[test]
fn a_chat_without_saved_flags_reads_default_flags_at_revision_0() {
    let mut store = Store::in_memory().unwrap();
    let chat = create(&mut store, None, None);
    assert_eq!(
        store.chat_tool_flags(chat.id).unwrap(),
        ToolFlagRecord::default()
    );
    assert!(matches!(
        store.chat_tool_flags(SessionId::new()),
        Err(StoreError::NotFound {
            kind: "session",
            ..
        })
    ));
}

#[test]
fn setting_flags_advances_the_revision_and_records_an_event() {
    let mut store = Store::in_memory().unwrap();
    let chat = create(&mut store, None, None);
    let saved = set(&mut store, chat.id, 0, flags(&["read", "grep"]));
    assert_eq!(
        saved,
        ToolFlagRecord {
            revision: 1,
            flags: flags(&["read", "grep"]),
        }
    );
    assert_eq!(store.chat_tool_flags(chat.id).unwrap(), saved);
    assert_eq!(
        events(&store, chat.id).last(),
        Some(&Event::ChatToolsChanged {
            record: saved.clone(),
        })
    );

    // A writer that read an older revision is refused and changes nothing.
    let stale = set_request(chat.id, 0, no_tools());
    assert!(matches!(
        refusal(&mut store, &stale),
        StoreError::Conflict(message) if message == "chat tool settings changed"
    ));
    assert_eq!(store.chat_tool_flags(chat.id).unwrap(), saved);

    // Default flags clear the selection but keep counting revisions, so the
    // stale writer still cannot succeed.
    let cleared = set(&mut store, chat.id, 1, ToolFlags::default());
    assert_eq!(
        cleared,
        ToolFlagRecord {
            revision: 2,
            flags: ToolFlags::default(),
        }
    );
    assert_eq!(store.chat_tool_flags(chat.id).unwrap(), cleared);
    assert!(matches!(
        refusal(&mut store, &set_request(chat.id, 1, no_tools())),
        StoreError::Conflict(_)
    ));
    assert!(matches!(
        refusal(&mut store, &stale),
        StoreError::Conflict(_)
    ));
    assert_eq!(
        events(&store, chat.id).last(),
        Some(&Event::ChatToolsChanged { record: cleared })
    );
}

#[test]
fn unchanged_flags_are_returned_without_a_write_or_an_event() {
    let mut store = Store::in_memory().unwrap();
    let chat = create(&mut store, None, None);
    let before = store.last_event_sequence().unwrap();
    let outcome = store
        .execute(&set_request(chat.id, 0, ToolFlags::default()), 2)
        .unwrap();
    assert_eq!(
        outcome.result,
        CommandResult::ChatTools(ToolFlagRecord::default())
    );
    assert_eq!(outcome.first_event, outcome.last_event + 1);
    assert_eq!(store.last_event_sequence().unwrap(), before);

    let saved = set(&mut store, chat.id, 0, excluding(&["bash"]));
    let before = store.last_event_sequence().unwrap();
    let again = store
        .execute(&set_request(chat.id, 1, excluding(&["bash"])), 3)
        .unwrap();
    assert_eq!(again.result, CommandResult::ChatTools(saved));
    assert_eq!(store.last_event_sequence().unwrap(), before);
}

#[test]
fn a_repeated_command_replays_its_receipt_and_a_reused_id_is_refused() {
    let mut store = Store::in_memory().unwrap();
    let chat = create(&mut store, None, None);
    let request = set_request(chat.id, 0, no_tools());
    let first = store.execute_with_disposition(&request, 2).unwrap();
    assert_eq!(first.disposition, CommandDisposition::Applied);
    let replay = store.execute_with_disposition(&request, 3).unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    assert_eq!(replay.outcome, first.outcome);
    let reused = CommandRequest {
        step_ms: None,
        id: request.id,
        command: Command::SetChatTools {
            session_id: chat.id,
            expected_revision: 0,
            flags: flags(&["read"]),
        },
    };
    assert!(matches!(
        refusal(&mut store, &reused),
        StoreError::Conflict(message) if message.contains("already used with another request")
    ));
    assert_eq!(store.chat_tool_flags(chat.id).unwrap().flags, no_tools());
}

#[test]
fn invalid_flags_and_deleted_or_unknown_chats_are_refused() {
    let mut store = Store::in_memory().unwrap();
    let chat = create(&mut store, None, None);
    for (bad, expected) in [
        (
            flags(&["read", "+grep"]),
            "tools: tool names cannot be mixed with +name or -name entries",
        ),
        (
            flags(&["+gr*p"]),
            "tools: +name and -name entries take exact tool names, not patterns: +gr*p",
        ),
        (flags(&[" read"]), "must not start or end with whitespace"),
        (excluding(&[""]), "exclude entries must be nonempty"),
    ] {
        let error = refusal(&mut store, &set_request(chat.id, 0, bad));
        assert!(
            matches!(&error, StoreError::Invalid(message) if message.contains(expected)),
            "{error}"
        );
    }
    assert_eq!(
        store.chat_tool_flags(chat.id).unwrap(),
        ToolFlagRecord::default()
    );

    assert!(matches!(
        refusal(&mut store, &set_request(SessionId::new(), 0, no_tools())),
        StoreError::NotFound {
            kind: "session",
            ..
        }
    ));

    store
        .execute(
            &CommandRequest::new(Command::ArchiveSession {
                session_id: chat.id,
                expected_revision: chat.metadata_revision,
            }),
            2,
        )
        .unwrap();
    assert!(matches!(
        refusal(&mut store, &set_request(chat.id, 0, no_tools())),
        StoreError::Invalid(message) if message == "chat is archived"
    ));
}

#[test]
fn a_new_chat_saves_its_flags_at_revision_0_in_the_creating_command() {
    let mut store = Store::in_memory().unwrap();
    let request = create_request(None, Some(flags(&["read"])));
    let outcome = store.execute(&request, 1).unwrap();
    let CommandResult::Session(chat) = &outcome.result else {
        panic!("expected a session");
    };
    assert_eq!(
        store.chat_tool_flags(chat.id).unwrap(),
        ToolFlagRecord {
            revision: 0,
            flags: flags(&["read"]),
        }
    );
    // The creation is the chat's only change: no tool flag event.
    assert!(matches!(
        events(&store, chat.id).as_slice(),
        [Event::SessionCreated(_), Event::BranchCreated(_)]
    ));
    // The same command replays; the same ID with other flags is refused.
    assert_eq!(store.execute(&request, 2).unwrap(), outcome);
    let Command::CreateSession {
        id,
        branch_id,
        parent_id,
        cwd,
        name,
        environment,
        ..
    } = request.command.clone()
    else {
        unreachable!();
    };
    let reused = CommandRequest {
        step_ms: None,
        id: request.id,
        command: Command::CreateSession {
            id,
            branch_id,
            parent_id,
            cwd,
            name,
            environment,
            tools: Some(no_tools()),
        },
    };
    assert!(matches!(
        refusal(&mut store, &reused),
        StoreError::Conflict(message) if message.contains("already used with another request")
    ));
    assert_eq!(
        store.chat_tool_flags(chat.id).unwrap().flags,
        flags(&["read"])
    );
    set(&mut store, chat.id, 0, ToolFlags::default());
}

#[test]
fn a_new_chat_with_invalid_or_default_flags_saves_none() {
    let mut store = Store::in_memory().unwrap();
    let invalid = create_request(None, Some(flags(&["-read", "bash"])));
    let Command::CreateSession { id, .. } = invalid.command else {
        unreachable!();
    };
    assert!(matches!(
        refusal(&mut store, &invalid),
        StoreError::Invalid(message) if message.contains("cannot be mixed")
    ));
    assert!(matches!(
        store.get_session(id),
        Err(StoreError::NotFound { .. })
    ));
    let chat = create(&mut store, None, Some(ToolFlags::default()));
    assert_eq!(
        store.chat_tool_flags(chat.id).unwrap(),
        ToolFlagRecord::default()
    );
    assert_eq!(store.tool_flag_chain(chat.id).unwrap(), vec![None]);
}

#[test]
fn a_fork_or_clone_copies_the_sources_own_flags_only() {
    let mut store = Store::in_memory().unwrap();
    let root = create(&mut store, None, Some(no_tools()));
    let child = create(&mut store, Some(root.id), Some(excluding(&["bash"])));
    let plain = create(&mut store, None, None);
    for chat in [&root, &child, &plain] {
        append(&mut store, chat, "copy me");
    }

    let copy = fork(&mut store, root.id);
    assert_eq!(
        store.chat_tool_flags(copy.id).unwrap(),
        ToolFlagRecord {
            revision: 0,
            flags: no_tools(),
        }
    );

    // A copy of a child is a root chat: it keeps the child's own flags but
    // not the ceiling its parent gave it, as agent permissions do.
    let copy = fork(&mut store, child.id);
    assert_eq!(copy.parent_id, None);
    assert_eq!(
        store.chat_tool_flags(copy.id).unwrap().flags,
        excluding(&["bash"])
    );
    assert_eq!(
        store.tool_flag_chain(copy.id).unwrap(),
        vec![Some(excluding(&["bash"]))]
    );

    let copy = fork(&mut store, plain.id);
    assert_eq!(
        store.chat_tool_flags(copy.id).unwrap(),
        ToolFlagRecord::default()
    );

    // The copy's flags are its own from then on.
    let copy = fork(&mut store, root.id);
    set(&mut store, copy.id, 0, flags(&["read"]));
    assert_eq!(store.chat_tool_flags(root.id).unwrap().flags, no_tools());
}

#[test]
fn the_chain_lists_the_chat_then_each_ancestor_to_its_root() {
    let mut store = Store::in_memory().unwrap();
    let root = create(&mut store, None, None);
    let child = create(&mut store, Some(root.id), None);
    let grandchild = create(&mut store, Some(child.id), None);
    // Below the tool flag step every level is listed, without flags.
    assert_eq!(
        store.tool_flag_chain(grandchild.id).unwrap(),
        vec![None, None, None]
    );
    assert_eq!(store.tool_flag_chain(root.id).unwrap(), vec![None]);

    set(&mut store, root.id, 0, flags(&["read", "bash"]));
    set(&mut store, grandchild.id, 0, excluding(&["bash"]));
    assert_eq!(
        store.tool_flag_chain(grandchild.id).unwrap(),
        vec![
            Some(excluding(&["bash"])),
            None,
            Some(flags(&["read", "bash"])),
        ]
    );
    assert_eq!(
        store.tool_flag_chain(child.id).unwrap(),
        vec![None, Some(flags(&["read", "bash"]))]
    );
    // A level whose saved flags were cleared adds no limit.
    set(&mut store, root.id, 1, ToolFlags::default());
    assert_eq!(
        store.tool_flag_chain(grandchild.id).unwrap(),
        vec![Some(excluding(&["bash"])), None, None]
    );
    // The chain resolves to the filter the executor applies.
    let filter = ToolFilter::resolve(
        &ToolSettings::default(),
        &store.tool_flag_chain(grandchild.id).unwrap(),
    );
    assert!(filter.is_child() && !filter.enables("bash") && filter.enables("read"));

    assert!(matches!(
        store.tool_flag_chain(SessionId::new()),
        Err(StoreError::NotFound {
            kind: "session",
            ..
        })
    ));
}

/// The state a client reads holds the chat's own record with its revision,
/// which a change expects, and the flags of each ancestor above it, the
/// parent first, as the chain lists them after the chat.
#[test]
fn a_chats_tool_state_holds_its_own_record_and_each_ancestors_flags() {
    let mut store = Store::in_memory().unwrap();
    let root = create(&mut store, None, None);
    let child = create(&mut store, Some(root.id), None);
    let grandchild = create(&mut store, Some(child.id), None);
    // Below the tool flag step every chat reads default flags at revision
    // 0, and every ancestor is listed.
    assert_eq!(
        store.chat_tools(grandchild.id).unwrap(),
        ChatToolsState {
            session_id: grandchild.id,
            record: ToolFlagRecord::default(),
            ancestors: vec![None, None],
        }
    );

    set(&mut store, root.id, 0, flags(&["read", "bash"]));
    set(&mut store, grandchild.id, 0, excluding(&["grep"]));
    let saved = set(&mut store, grandchild.id, 1, excluding(&["bash"]));
    assert_eq!(saved.revision, 2);
    let state = store.chat_tools(grandchild.id).unwrap();
    assert_eq!(
        state,
        ChatToolsState {
            session_id: grandchild.id,
            record: saved,
            ancestors: vec![None, Some(flags(&["read", "bash"]))],
        }
    );
    let chain = store.tool_flag_chain(grandchild.id).unwrap();
    assert_eq!(chain[0].as_ref(), Some(&state.record.flags));
    assert_eq!(chain[1..], state.ancestors[..]);
    // A root has no ancestors, and a chat whose saved flags were cleared
    // keeps the revision they reached.
    let cleared = set(&mut store, root.id, 1, ToolFlags::default());
    assert_eq!(
        store.chat_tools(root.id).unwrap(),
        ChatToolsState {
            session_id: root.id,
            record: cleared,
            ancestors: Vec::new(),
        }
    );
    assert_eq!(
        store.chat_tools(child.id).unwrap().ancestors,
        vec![None::<ToolFlags>]
    );

    // A deleted chat is read as it is; only a change refuses it.
    store
        .execute(
            &CommandRequest::new(Command::ArchiveSession {
                session_id: root.id,
                expected_revision: store.get_session(root.id).unwrap().metadata_revision,
            }),
            2,
        )
        .unwrap();
    assert!(store.get_session(grandchild.id).unwrap().archived);
    assert_eq!(
        store.chat_tools(grandchild.id).unwrap(),
        ChatToolsState {
            ancestors: vec![None, None],
            ..state
        }
    );
    assert!(matches!(
        store.chat_tools(SessionId::new()),
        Err(StoreError::NotFound {
            kind: "session",
            ..
        })
    ));
}

#[test]
fn a_deleted_ancestor_still_caps_its_descendants() {
    let mut store = Store::in_memory().unwrap();
    let root = create(&mut store, None, Some(no_tools()));
    let child = create(&mut store, Some(root.id), None);
    store
        .execute(
            &CommandRequest::new(Command::ArchiveSession {
                session_id: root.id,
                expected_revision: root.metadata_revision,
            }),
            2,
        )
        .unwrap();
    assert_eq!(
        store.tool_flag_chain(child.id).unwrap(),
        vec![None, Some(no_tools())]
    );
}

/// A chat may sit at most 17 levels deep, root included: an agent tree's
/// depth. A deeper child is refused before anything is written.
#[test]
fn chats_nest_at_most_17_levels_deep() {
    let mut store = Store::in_memory().unwrap();
    let mut leaf = create(&mut store, None, Some(excluding(&["bash"])));
    for _ in 1..17 {
        leaf = create(&mut store, Some(leaf.id), None);
    }
    let chain = store.tool_flag_chain(leaf.id).unwrap();
    assert_eq!(chain.len(), 17);
    assert_eq!(chain.last(), Some(&Some(excluding(&["bash"]))));

    let before = store.last_event_sequence().unwrap();
    let deeper = create_request(Some(leaf.id), None);
    let Command::CreateSession { id, .. } = deeper.command else {
        unreachable!();
    };
    assert!(matches!(
        refusal(&mut store, &deeper),
        StoreError::Invalid(message)
            if message == "chats nest at most 17 levels deep, counting the root chat"
    ));
    assert!(matches!(
        store.get_session(id),
        Err(StoreError::NotFound { .. })
    ));
    assert_eq!(store.last_event_sequence().unwrap(), before);
    // A sibling of the deepest chat's parent still fits.
    let parent = store.get_session(leaf.id).unwrap().parent_id;
    create(&mut store, parent, None);
}
