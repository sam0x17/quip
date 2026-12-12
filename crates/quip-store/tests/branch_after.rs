//! `Store::read_branch_after`: the nodes a client that shows a branch's
//! newest page has not read yet (performance design R-P3).

use quip_store::{MAX_PAGE_BYTES, Store, StoreError, record_bytes_read};
use quip_types::*;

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
            cwd: "/synthetic/project with spaces".into(),
            name: name.into(),
            environment: None,
            tools: None,
        },
    ) {
        CommandResult::Session(session) => session,
        other => panic!("unexpected {other:?}"),
    }
}

fn append(store: &mut Store, session: &Session, branch: BranchId, text: &str) -> ConversationNode {
    let revision = store.get_branch(branch).unwrap().context_revision;
    match execute(
        store,
        Command::AppendNode {
            session_id: session.id,
            branch_id: branch,
            expected_revision: revision,
            id: NodeId::new(),
            payload: NodePayload::Message(Message::text(Role::User, text)),
            lease: None,
            consume_mail: None,
        },
    ) {
        CommandResult::Node { node, .. } => node,
        other => panic!("unexpected {other:?}"),
    }
}

fn ids(nodes: &[ConversationNode]) -> Vec<NodeId> {
    nodes.iter().map(|node| node.id).collect()
}

fn conflict(result: Result<Vec<ConversationNode>, StoreError>) {
    assert!(
        matches!(&result, Err(StoreError::Conflict(message)) if message.contains("not on the requested branch")),
        "{result:?}"
    );
}

#[test]
fn the_nodes_after_a_node_on_the_path_come_newest_first() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, "after");
    let branch = session.active_branch;
    let nodes: Vec<_> = (0..6)
        .map(|index| append(&mut store, &session, branch, &format!("message {index}")))
        .collect();
    // At the head, nothing is new.
    assert!(
        store
            .read_branch_after(branch, nodes[5].id, 100)
            .unwrap()
            .is_empty()
    );
    // After an older node: every node after it, as the branch's own page
    // has them, the last one its child.
    let after = store.read_branch_after(branch, nodes[2].id, 100).unwrap();
    assert_eq!(ids(&after), [nodes[5].id, nodes[4].id, nodes[3].id]);
    assert_eq!(after.last().unwrap().parent, Some(nodes[2].id));
    assert_eq!(after, store.read_branch(branch, None, 3).unwrap());
    // After the root, everything else.
    let after = store.read_branch_after(branch, nodes[0].id, 100).unwrap();
    assert_eq!(after.len(), 5);
    assert_eq!(after.last().unwrap().id, nodes[1].id);
    // A limit that just fits still reaches the node.
    let after = store.read_branch_after(branch, nodes[2].id, 3).unwrap();
    assert_eq!(after.last().unwrap().parent, Some(nodes[2].id));
}

#[test]
fn a_node_off_the_current_path_is_a_conflict() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, "forks");
    let branch = session.active_branch;
    let first = append(&mut store, &session, branch, "first");
    let second = append(&mut store, &session, branch, "second");
    let fork = BranchId::new();
    execute(
        &mut store,
        Command::ForkBranch {
            session_id: session.id,
            id: fork,
            from: Some(first.id),
        },
    );
    execute(
        &mut store,
        Command::SelectBranch {
            session_id: session.id,
            expected_revision: 0,
            branch_id: fork,
        },
    );
    let forked = append(&mut store, &session, fork, "forked");
    // The fork shares `first`, but not the abandoned `second`.
    assert_eq!(
        ids(&store.read_branch_after(fork, first.id, 100).unwrap()),
        [forked.id]
    );
    conflict(store.read_branch_after(fork, second.id, 100));
    conflict(store.read_branch_after(branch, forked.id, 100));
    // Another chat's node, a node that does not exist, and any node of a
    // branch with no nodes.
    let other = create(&mut store, "other");
    let foreign = append(&mut store, &other, other.active_branch, "foreign");
    conflict(store.read_branch_after(fork, foreign.id, 100));
    conflict(store.read_branch_after(fork, NodeId::new(), 100));
    let empty = create(&mut store, "empty");
    conflict(store.read_branch_after(empty.active_branch, first.id, 100));
    // An unknown branch is not found, as for a full read.
    assert!(matches!(
        store.read_branch_after(BranchId::new(), first.id, 100),
        Err(StoreError::NotFound { .. })
    ));
}

#[test]
fn a_page_that_stops_at_its_bounds_is_the_branchs_newest_page() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, "bounded");
    let branch = session.active_branch;
    let nodes: Vec<_> = (0..12)
        .map(|index| append(&mut store, &session, branch, &format!("message {index}")))
        .collect();
    // More arrived than the limit allows: the newest page, whose oldest node
    // is not the child of `after`.
    let page = store.read_branch_after(branch, nodes[1].id, 4).unwrap();
    assert_eq!(page, store.read_branch(branch, None, 4).unwrap());
    assert_ne!(page.last().unwrap().parent, Some(nodes[1].id));
    // Off the path, the same overflow is still a conflict.
    conflict(store.read_branch_after(branch, NodeId::new(), 4));
    // A zero limit reads nothing for a node on the path.
    assert!(
        store
            .read_branch_after(branch, nodes[1].id, 0)
            .unwrap()
            .is_empty()
    );
    conflict(store.read_branch_after(branch, NodeId::new(), 0));
    assert!(matches!(
        store.read_branch_after(branch, nodes[1].id, MAX_QUERY_ITEMS + 1),
        Err(StoreError::Invalid(_))
    ));

    // Pages stop at the byte bound too.
    let large = create(&mut store, "large");
    let branch = large.active_branch;
    let start = append(&mut store, &large, branch, "start");
    let text = "x".repeat(700_000);
    for _ in 0..6 {
        append(&mut store, &large, branch, &text);
    }
    let page = store.read_branch_after(branch, start.id, 1000).unwrap();
    assert!(page.len() < 6);
    assert!(serde_json::to_vec(&page).unwrap().len() < MAX_PAGE_BYTES + 100);
    assert_eq!(page, store.read_branch(branch, None, 1000).unwrap());
}

/// The walk stops at `after`, so a page of new nodes reads only their
/// records and the branch's, however long the chat is.
#[test]
fn a_page_reads_only_the_records_it_returns() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, "long");
    let branch = session.active_branch;
    let mut last = None;
    for index in 0..300 {
        last = Some(append(&mut store, &session, branch, &format!("message {index}")).id);
    }
    let tail = last.unwrap();
    let new = append(&mut store, &session, branch, "new");
    let before = record_bytes_read();
    let page = store.read_branch_after(branch, tail, 100).unwrap();
    let counted = record_bytes_read().wrapping_sub(before);
    assert_eq!(ids(&page), [new.id]);
    let branch_record = serde_json::to_string(&store.get_branch(branch).unwrap())
        .unwrap()
        .len();
    let node_record = serde_json::to_string(&page[0]).unwrap().len();
    assert_eq!(counted, (branch_record + node_record) as u64);
}
