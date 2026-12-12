use quip_store::{MAX_PAGE_BYTES, Store, StoreError};
use quip_types::*;
use rusqlite::{Connection, params};
use std::collections::BTreeSet;

fn create(store: &mut Store, number: u128, updated_at: TimestampMs, cwd: &str) -> Session {
    let outcome = store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: SessionId(uuid::Uuid::from_u128(number)),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: cwd.into(),
                name: format!("session {number}"),
                environment: None,
                tools: None,
            }),
            updated_at,
        )
        .unwrap();
    let CommandResult::Session(session) = outcome.result else {
        panic!("expected session");
    };
    session
}

fn cursor(session: &Session) -> SessionCursor {
    SessionCursor {
        updated_at: session.updated_at,
        id: session.id,
    }
}

fn descending(sessions: &mut [Session]) {
    sessions.sort_by_key(|session| std::cmp::Reverse((session.updated_at, session.id)));
}

fn all_pages(store: &Store, limit: u32) -> Vec<Session> {
    let mut result = Vec::new();
    let mut before = None;
    let mut seen = BTreeSet::new();
    loop {
        let page = store.list_sessions_page(before, limit).unwrap();
        if page.is_empty() {
            break;
        }
        assert!(page.len() <= limit as usize);
        assert!(
            page.iter().all(|session| seen.insert(session.id)),
            "unchanged data must not repeat sessions across pages"
        );
        let bytes: usize = page
            .iter()
            .map(|session| serde_json::to_vec(session).unwrap().len())
            .sum();
        assert!(bytes <= MAX_PAGE_BYTES);
        let next = cursor(page.last().unwrap());
        assert_ne!(
            before,
            Some(next),
            "nonempty page must advance its exclusive cursor"
        );
        before = Some(next);
        result.extend(page);
    }
    result
}

#[test]
fn more_than_one_thousand_sessions_page_without_gaps_or_tie_duplicates() {
    let mut store = Store::in_memory().unwrap();
    let mut expected = (1..=1237)
        .map(|number| {
            // ID and timestamp order intentionally differ, with many tied rows.
            create(&mut store, number, ((number * 7) % 11) as u64, "/fixture")
        })
        .collect::<Vec<_>>();
    descending(&mut expected);
    let first = store.list_sessions_page(None, MAX_QUERY_ITEMS).unwrap();
    assert_eq!(first.len(), MAX_QUERY_ITEMS as usize);
    assert_eq!(first, expected[..MAX_QUERY_ITEMS as usize]);
    assert_eq!(store.list_sessions(MAX_QUERY_ITEMS).unwrap(), first);
    assert_eq!(all_pages(&store, 137), expected);
    assert_eq!(all_pages(&store, MAX_QUERY_ITEMS), expected);
}

#[test]
fn timestamp_ties_use_the_full_exclusive_cursor_even_when_its_row_changes() {
    let mut store = Store::in_memory().unwrap();
    let oldest = create(&mut store, 1, 9, "/fixture");
    let low_tie = create(&mut store, 2, 10, "/fixture");
    let high_tie = create(&mut store, 3, 10, "/fixture");
    let newest = create(&mut store, 4, 11, "/fixture");
    assert_eq!(
        store.list_sessions_page(None, 2).unwrap(),
        [newest, high_tie.clone()]
    );
    let boundary = cursor(&high_tie);
    store
        .execute(
            &CommandRequest::new(Command::RenameSession {
                session_id: high_tie.id,
                expected_revision: high_tie.metadata_revision,
                name: "moved to the front".into(),
            }),
            20,
        )
        .unwrap();
    assert_eq!(
        store.list_sessions_page(Some(boundary), 100).unwrap(),
        [low_tie, oldest]
    );
    let unseen_position = SessionCursor {
        updated_at: 10,
        id: SessionId(uuid::Uuid::from_u128(100)),
    };
    assert_eq!(
        store
            .list_sessions_page(Some(unseen_position), 100)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn byte_bounded_pages_continue_until_empty_instead_of_stopping_at_a_short_page() {
    let mut store = Store::in_memory().unwrap();
    // Store accepts bounded absolute paths independently of the current host's
    // filesystem, allowing a valid session row to exercise the byte boundary.
    let cwd = format!("/{}", "p".repeat(16_383));
    let mut expected = (1..=150)
        .map(|number| create(&mut store, number, 1, &cwd))
        .collect::<Vec<_>>();
    descending(&mut expected);
    let first = store.list_sessions_page(None, MAX_QUERY_ITEMS).unwrap();
    assert!(!first.is_empty());
    assert!(first.len() < expected.len());
    assert!(first.len() < MAX_QUERY_ITEMS as usize);
    assert_eq!(first, expected[..first.len()]);
    assert_eq!(all_pages(&store, MAX_QUERY_ITEMS), expected);
}

#[test]
fn archived_sessions_are_omitted_and_archived_cursors_remain_valid_positions() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let oldest = create(&mut store, 1, 1, "/fixture");
    let mut archived = create(&mut store, 2, 2, "/fixture");
    let newest = create(&mut store, 3, 3, "/fixture");
    drop(store);
    // There is no archive command yet. Keep the materialized row's indexed
    // fields and serialized record consistent in this synthetic archive fixture.
    archived.archived = true;
    let database = Connection::open(&path).unwrap();
    database
        .execute(
            "UPDATE sessions SET archived = 1, record = ?1 WHERE id = ?2",
            params![
                serde_json::to_string(&archived).unwrap(),
                archived.id.to_string()
            ],
        )
        .unwrap();
    drop(database);
    let store = Store::open(&path).unwrap();
    assert!(store.get_session(archived.id).unwrap().archived);
    assert_eq!(all_pages(&store, 1), [newest, oldest.clone()]);
    assert_eq!(
        store
            .list_sessions_page(Some(cursor(&archived)), 100)
            .unwrap(),
        [oldest]
    );
}

#[test]
fn cursor_timestamp_and_item_limit_are_validated_without_overflow() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, 1, 1, "/fixture");
    assert!(store.list_sessions_page(None, 0).unwrap().is_empty());
    assert!(
        store
            .list_sessions_page(Some(cursor(&session)), 0)
            .unwrap()
            .is_empty()
    );
    for limit in [MAX_QUERY_ITEMS + 1, u32::MAX] {
        assert!(matches!(
            store.list_sessions_page(None, limit),
            Err(StoreError::Invalid(_))
        ));
    }
    for timestamp in [i64::MAX as u64 + 1, u64::MAX] {
        for limit in [0, 100] {
            assert!(matches!(
                store.list_sessions_page(
                    Some(SessionCursor {
                        updated_at: timestamp,
                        id: session.id
                    }),
                    limit
                ),
                Err(StoreError::Invalid(_))
            ));
        }
    }
    assert_eq!(
        store
            .list_sessions_page(
                Some(SessionCursor {
                    updated_at: i64::MAX as u64,
                    id: session.id
                }),
                100
            )
            .unwrap(),
        [session]
    );
    assert!(
        store
            .list_sessions_page(
                Some(SessionCursor {
                    updated_at: 0,
                    id: SessionId(uuid::Uuid::nil())
                }),
                100
            )
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_rescan_finds_sessions_that_move_above_an_in_progress_cursor() {
    let mut store = Store::in_memory().unwrap();
    let oldest = create(&mut store, 1, 1, "/fixture");
    let middle = create(&mut store, 2, 2, "/fixture");
    let newest = create(&mut store, 3, 3, "/fixture");
    let first = store.list_sessions_page(None, 1).unwrap();
    assert_eq!(first, std::slice::from_ref(&newest));
    store
        .execute(
            &CommandRequest::new(Command::RenameSession {
                session_id: middle.id,
                expected_revision: middle.metadata_revision,
                name: "updated while listing".into(),
            }),
            4,
        )
        .unwrap();
    assert_eq!(
        store
            .list_sessions_page(Some(cursor(&first[0])), 100)
            .unwrap(),
        std::slice::from_ref(&oldest)
    );
    assert_eq!(
        all_pages(&store, 1),
        [store.get_session(middle.id).unwrap(), newest, oldest]
    );
}

/// A command line names a chat by its whole ID or by the start of it. The
/// whole ID finds the chat even once it is deleted; the start of one finds
/// the most recently updated chat left, one stored in the given directory
/// before any other.
#[test]
fn a_reference_names_a_chat_by_its_id_or_the_start_of_it() {
    let mut store = Store::in_memory().unwrap();
    let id = |high: u128, low: u128| (high << 112) | low;
    let older_here = create(&mut store, id(0xabc1, 1), 5, "/here");
    let elsewhere = create(&mut store, id(0xabc2, 2), 9, "/elsewhere");
    let here = create(&mut store, id(0xabc3, 3), 7, "/here");
    fn found(store: &Store, reference: &str, cwd: &str) -> Option<SessionId> {
        store
            .resolve_session(reference, cwd)
            .unwrap()
            .map(|session| session.id)
    }
    assert_eq!(found(&store, "abc", "/here"), Some(here.id));
    assert_eq!(found(&store, "abc", "/elsewhere"), Some(elsewhere.id));
    assert_eq!(found(&store, "abc", "/nowhere"), Some(elsewhere.id));
    assert_eq!(found(&store, "ABC1", "/elsewhere"), Some(older_here.id));
    assert_eq!(found(&store, "abc30000-0", "/elsewhere"), Some(here.id));
    assert_eq!(
        found(&store, &elsewhere.id.to_string().to_uppercase(), "/here"),
        Some(elsewhere.id)
    );
    // Nothing else can be the start of an ID.
    for none in [
        "",
        "def",
        "abc*",
        "abc%",
        "abc_",
        "g",
        " abc",
        &"a".repeat(37),
    ] {
        assert_eq!(found(&store, none, "/here"), None, "{none:?}");
    }

    store
        .execute(
            &CommandRequest::new(Command::ArchiveSession {
                session_id: here.id,
                expected_revision: here.metadata_revision,
            }),
            10,
        )
        .unwrap();
    assert_eq!(found(&store, "abc", "/here"), Some(older_here.id));
    assert_eq!(found(&store, "abc3", "/here"), None);
    let deleted = store
        .resolve_session(&here.id.to_string(), "/elsewhere")
        .unwrap()
        .unwrap();
    assert_eq!(deleted.id, here.id);
    assert!(deleted.archived);
}

/// The start of an ID names a root chat before a sub-agent's chat, even a
/// more recently updated one stored in the given directory, since a root and
/// the chats it spawns soon after share the start of their IDs. A start
/// only a sub-agent's chat has, or its whole ID, still names it.
#[test]
fn the_start_of_an_id_names_a_root_chat_before_a_sub_agents() {
    let mut store = Store::in_memory().unwrap();
    let id = |high: u128, low: u128| (high << 112) | low;
    let root = create(&mut store, id(0xabc1, 1), 5, "/elsewhere");
    let outcome = store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: SessionId(uuid::Uuid::from_u128(id(0xabc2, 2))),
                branch_id: BranchId::new(),
                parent_id: Some(root.id),
                cwd: "/here".into(),
                name: "child".into(),
                environment: None,
                tools: None,
            }),
            9,
        )
        .unwrap();
    let CommandResult::Session(child) = outcome.result else {
        panic!("expected session");
    };
    assert_eq!(child.parent_id, Some(root.id));
    let found = |reference: &str| {
        store
            .resolve_session(reference, "/here")
            .unwrap()
            .map(|session| session.id)
    };
    assert_eq!(found("abc"), Some(root.id));
    assert_eq!(found("abc2"), Some(child.id));
    assert_eq!(found(&child.id.to_string()), Some(child.id));
}
