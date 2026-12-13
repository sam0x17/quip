use quip_store::{MAX_PAGE_BYTES, Store, StoreError};
use quip_types::*;
use std::collections::HashSet;

fn execute(store: &mut Store, command: Command) -> CommandResult {
    store
        .execute(&CommandRequest::new(command), 1000)
        .unwrap()
        .result
}

fn create(store: &mut Store, name: &str) -> Session {
    match execute(
        store,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: "/synthetic/project".into(),
            name: name.into(),
            environment: Some(EnvironmentId::new()),
            tools: None,
        },
    ) {
        CommandResult::Session(session) => session,
        other => panic!("unexpected {other:?}"),
    }
}

/// Appends to the chat's current active branch and returns the new node's ID.
fn append(store: &mut Store, session_id: SessionId, role: Role, text: &str) -> NodeId {
    append_at(store, session_id, role, text, 1000)
}

/// As [`append`], at the time `now`.
fn append_at(
    store: &mut Store,
    session_id: SessionId,
    role: Role,
    text: &str,
    now: TimestampMs,
) -> NodeId {
    let session = store.get_session(session_id).unwrap();
    let branch = store.get_branch(session.active_branch).unwrap();
    let id = NodeId::new();
    store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id,
                branch_id: branch.id,
                expected_revision: branch.context_revision,
                id,
                payload: NodePayload::Message(Message::text(role, text)),
                lease: None,
                consume_mail: None,
            }),
            now,
        )
        .unwrap();
    id
}

fn all_pages(store: &Store, session_id: SessionId, limit: u32) -> Vec<ConversationNode> {
    let mut nodes: Vec<ConversationNode> = Vec::new();
    loop {
        let after = nodes.last().map(|node| node.id);
        let page = store.read_session_nodes(session_id, after, limit).unwrap();
        if page.is_empty() {
            return nodes;
        }
        assert!(page.len() <= limit as usize);
        nodes.extend(page);
    }
}

#[test]
fn session_node_pages_hold_every_branch_of_one_chat_in_append_order() {
    let mut store = Store::in_memory().unwrap();
    let chat = create(&mut store, "paged");
    let other = create(&mut store, "other");
    let mut appended = Vec::new();
    appended.push(append(&mut store, chat.id, Role::User, "first task"));
    append(&mut store, other.id, Role::User, "elsewhere");
    appended.push(append(&mut store, chat.id, Role::Assistant, "first answer"));
    let retry = append(&mut store, chat.id, Role::User, "second task");
    appended.push(retry);
    appended.push(append(
        &mut store,
        chat.id,
        Role::Assistant,
        "second answer",
    ));
    // Going back to the second task leaves its branch for a new one.
    let session = store.get_session(chat.id).unwrap();
    let branch = store.get_branch(session.active_branch).unwrap();
    let CommandResult::Session(moved) = execute(
        &mut store,
        Command::NavigateTree {
            session_id: chat.id,
            expected_revision: session.metadata_revision,
            expected_context_revision: branch.context_revision,
            node_id: retry,
            branch_id: BranchId::new(),
        },
    ) else {
        panic!("expected the chat on a new branch");
    };
    assert_ne!(moved.active_branch, chat.active_branch);
    append(&mut store, other.id, Role::Assistant, "still elsewhere");
    appended.push(append(&mut store, chat.id, Role::User, "another task"));
    appended.push(append(
        &mut store,
        chat.id,
        Role::Assistant,
        "another answer",
    ));

    for limit in [1, 2, 4, 1000] {
        let nodes = all_pages(&store, chat.id, limit);
        assert_eq!(
            nodes.iter().map(|node| node.id).collect::<Vec<_>>(),
            appended,
            "limit {limit}"
        );
        let mut seen = HashSet::new();
        for node in &nodes {
            assert_eq!(node.session_id, chat.id);
            assert!(node.parent.is_none_or(|parent| seen.contains(&parent)));
            seen.insert(node.id);
        }
        let branches: HashSet<_> = nodes.iter().map(|node| node.branch_id).collect();
        assert_eq!(branches.len(), 2, "both branches are read");
    }
    assert_eq!(
        store
            .read_session_nodes(chat.id, Some(appended[3]), 2)
            .unwrap()
            .iter()
            .map(|node| node.id)
            .collect::<Vec<_>>(),
        appended[4..]
    );
    let last = *appended.last().unwrap();
    assert!(
        store
            .read_session_nodes(chat.id, Some(last), 10)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .read_session_nodes(chat.id, None, 0)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn session_node_pages_refuse_unknown_chats_and_cursors_and_oversized_limits() {
    let mut store = Store::in_memory().unwrap();
    let chat = create(&mut store, "paged");
    let other = create(&mut store, "other");
    let foreign = append(&mut store, other.id, Role::User, "not this chat's");
    assert!(
        store
            .read_session_nodes(chat.id, None, 10)
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        store.read_session_nodes(SessionId::new(), None, 10),
        Err(StoreError::NotFound { .. })
    ));
    // Another chat's node is not one of this chat's, as an unknown ID is not.
    for cursor in [foreign, NodeId::new()] {
        assert!(matches!(
            store.read_session_nodes(chat.id, Some(cursor), 10),
            Err(StoreError::NotFound { kind: "node", id }) if id == cursor.to_string()
        ));
    }
    assert!(matches!(
        store.read_session_nodes(chat.id, None, MAX_QUERY_ITEMS + 1),
        Err(StoreError::Invalid(_))
    ));
}

#[test]
fn session_node_pages_stop_at_the_page_byte_limit() {
    let mut store = Store::in_memory().unwrap();
    let chat = create(&mut store, "large");
    // Two nodes fit a page; three pass its byte limit.
    let text = "x".repeat(MAX_PAGE_BYTES * 2 / 5);
    let appended: Vec<_> = (0..4)
        .map(|_| append(&mut store, chat.id, Role::User, &text))
        .collect();
    let first = store.read_session_nodes(chat.id, None, 10).unwrap();
    assert_eq!(first.len(), 2);
    let rest = store
        .read_session_nodes(chat.id, Some(first[1].id), 10)
        .unwrap();
    assert_eq!(
        first
            .iter()
            .chain(&rest)
            .map(|node| node.id)
            .collect::<Vec<_>>(),
        appended
    );
}

#[test]
fn session_node_times_follow_the_ids_given_and_only_this_chats_nodes() {
    let mut store = Store::in_memory().unwrap();
    let chat = create(&mut store, "timed");
    let other = create(&mut store, "other");
    let first = append_at(&mut store, chat.id, Role::User, "first", 2000);
    let second = append_at(&mut store, chat.id, Role::Assistant, "second", 3000);
    let foreign = append_at(&mut store, other.id, Role::User, "elsewhere", 4000);
    assert_eq!(
        store
            .session_node_times(chat.id, &[second, first, second])
            .unwrap(),
        [3000, 2000, 3000]
    );
    // The times are the nodes' own.
    for id in [first, second] {
        assert_eq!(
            store.session_node_times(chat.id, &[id]).unwrap(),
            [store.get_session_node(chat.id, id).unwrap().created_at]
        );
    }
    assert!(store.session_node_times(chat.id, &[]).unwrap().is_empty());
    for missing in [foreign, NodeId::new()] {
        assert!(matches!(
            store.session_node_times(chat.id, &[first, missing]),
            Err(StoreError::NotFound { kind: "node", id }) if id == missing.to_string()
        ));
    }
    assert!(matches!(
        store.session_node_times(SessionId::new(), &[first]),
        Err(StoreError::NotFound {
            kind: "session",
            ..
        })
    ));
    let too_many = vec![first; MAX_QUERY_ITEMS as usize + 1];
    assert!(matches!(
        store.session_node_times(chat.id, &too_many),
        Err(StoreError::Invalid(_))
    ));
}
