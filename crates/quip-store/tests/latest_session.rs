//! `Store::latest_session_at`: the chat `quip continue` opens in a
//! directory, found in one read (performance design R-P14), is the first
//! chat a walk through the session list, newest first, would match.

use quip_store::Store;
use quip_types::*;
use std::path::Path;

fn execute(store: &mut Store, command: Command, now: TimestampMs) -> CommandResult {
    store
        .execute(&CommandRequest::new(command), now)
        .unwrap()
        .result
}

fn create(store: &mut Store, cwd: &str, parent_id: Option<SessionId>, now: TimestampMs) -> Session {
    create_with(store, SessionId::new(), cwd, parent_id, now)
}

fn create_with(
    store: &mut Store,
    id: SessionId,
    cwd: &str,
    parent_id: Option<SessionId>,
    now: TimestampMs,
) -> Session {
    match execute(
        store,
        Command::CreateSession {
            id,
            branch_id: BranchId::new(),
            parent_id,
            cwd: cwd.into(),
            name: String::new(),
            environment: None,
            tools: None,
        },
        now,
    ) {
        CommandResult::Session(session) => session,
        other => panic!("unexpected {other:?}"),
    }
}

/// Appends a message at `now`, which moves the chat to the top of the list.
fn touch(store: &mut Store, session: &Session, now: TimestampMs) {
    let branch = store.get_branch(session.active_branch).unwrap();
    execute(
        store,
        Command::AppendNode {
            session_id: session.id,
            branch_id: branch.id,
            expected_revision: branch.context_revision,
            id: NodeId::new(),
            payload: NodePayload::Message(Message::text(Role::User, "Again.")),
            lease: None,
            consume_mail: None,
        },
        now,
    );
}

fn archive(store: &mut Store, session: &Session, now: TimestampMs) {
    let session = store.get_session(session.id).unwrap();
    execute(
        store,
        Command::ArchiveSession {
            session_id: session.id,
            expected_revision: session.metadata_revision,
        },
        now,
    );
}

/// What a terminal found before the request: the first chat of the session
/// list, newest first, that is listed, a root chat and stored in `cwd`.
fn walked(store: &Store, cwd: &str) -> Option<SessionId> {
    let mut before = None;
    loop {
        let page = store.list_sessions_page(before, 2).unwrap();
        let last = page.last()?;
        if let Some(session) = page.iter().find(|session| {
            !session.archived
                && session.parent_id.is_none()
                && Path::new(&session.cwd) == Path::new(cwd)
        }) {
            return Some(session.id);
        }
        before = Some(SessionCursor {
            updated_at: last.updated_at,
            id: last.id,
        });
    }
}

fn latest(store: &Store, cwd: &str) -> Option<SessionId> {
    let found = store
        .latest_session_at(cwd)
        .unwrap()
        .map(|session| session.id);
    assert_eq!(found, walked(store, cwd), "for {cwd:?}");
    found
}

#[test]
fn the_newest_root_chat_in_the_directory_is_found() {
    let mut store = Store::in_memory().unwrap();
    let older = create(&mut store, "/work/project", None, 1_000);
    let target = create(&mut store, "/work/project", None, 2_000);
    // Newer, but elsewhere, a sub-agent's or deleted.
    create(&mut store, "/work/other", None, 3_000);
    let nested = create(&mut store, "/work/project/nested", None, 3_500);
    create(&mut store, "/work/project", Some(older.id), 4_000);
    let deleted = create(&mut store, "/work/project", None, 5_000);
    archive(&mut store, &deleted, 6_000);

    assert_eq!(latest(&store, "/work/project"), Some(target.id));
    // Directories compare by their components.
    assert_eq!(latest(&store, "/work/project/"), Some(target.id));
    assert_eq!(latest(&store, "/work/./project"), Some(target.id));
    assert_eq!(latest(&store, "/work/project/nested"), Some(nested.id));
    assert_eq!(latest(&store, "/work"), None);
    assert_eq!(latest(&store, "/elsewhere"), None);
    assert_eq!(latest(&store, ""), None);

    // A reply moves the older chat ahead; deleting it, and with it its
    // sub-agent's chat, leaves the target.
    touch(&mut store, &older, 7_000);
    assert_eq!(latest(&store, "/work/project"), Some(older.id));
    archive(&mut store, &older, 8_000);
    assert_eq!(latest(&store, "/work/project"), Some(target.id));
    archive(&mut store, &target, 9_000);
    assert_eq!(latest(&store, "/work/project"), None);
}

/// Chats updated at the same moment are ordered by ID, as the list orders
/// them.
#[test]
fn chats_updated_together_are_ordered_by_id() {
    let mut store = Store::in_memory().unwrap();
    let low = SessionId("00000000-0000-7000-8000-000000000001".parse().unwrap());
    let high = SessionId("ffffffff-ffff-7fff-bfff-ffffffffffff".parse().unwrap());
    create_with(&mut store, low, "/work/project", None, 1_000);
    create_with(&mut store, high, "/work/project", None, 1_000);
    assert_eq!(latest(&store, "/work/project"), Some(high));
}
