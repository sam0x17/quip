use quip_store::{MAX_PAGE_BYTES, Store, StoreError};
use quip_types::*;
use rusqlite::Connection;

fn execute(store: &mut Store, command: Command) -> CommandOutcome {
    store.execute(&CommandRequest::new(command), 1000).unwrap()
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
    )
    .result
    {
        CommandResult::Session(session) => session,
        other => panic!("unexpected {other:?}"),
    }
}

fn rename(session: &Session, revision: Revision, name: &str) -> Command {
    Command::RenameSession {
        session_id: session.id,
        expected_revision: revision,
        name: name.into(),
    }
}

fn append(store: &mut Store, session: &Session, text: &str) -> CommandOutcome {
    let revision = store
        .get_branch(session.active_branch)
        .unwrap()
        .context_revision;
    execute(
        store,
        Command::AppendNode {
            session_id: session.id,
            branch_id: session.active_branch,
            expected_revision: revision,
            id: NodeId::new(),
            payload: NodePayload::Message(Message::text(Role::User, text)),
            lease: None,
            consume_mail: None,
        },
    )
}

fn sequences(events: &[JournalEvent]) -> Vec<EventSequence> {
    events.iter().map(|event| event.sequence).collect()
}

#[test]
fn session_event_pages_hold_only_that_chats_events_in_journal_order() {
    let mut store = Store::in_memory().unwrap();
    let first = create(&mut store, "first");
    let second = create(&mut store, "second");
    for revision in 0..3 {
        execute(
            &mut store,
            rename(&first, revision, &format!("first {revision}")),
        );
        execute(
            &mut store,
            rename(&second, revision, &format!("second {revision}")),
        );
    }
    let all = store.read_events(0, 1000).unwrap();
    let expected: Vec<_> = all
        .iter()
        .filter(|event| event.session_id == first.id)
        .cloned()
        .collect();
    assert_eq!(expected.len(), 5, "creation, branch and three renames");
    assert_eq!(
        store.read_session_events(first.id, 0, 1000).unwrap(),
        expected
    );

    let page = store.read_session_events(first.id, 0, 2).unwrap();
    assert_eq!(page, expected[..2]);
    let rest = store
        .read_session_events(first.id, page[1].sequence, 1000)
        .unwrap();
    assert_eq!(rest, expected[2..]);
    // A cursor between two of the chat's events is exclusive like any other.
    let between = expected[3].sequence - 1;
    assert_ne!(between, expected[2].sequence);
    assert_eq!(
        sequences(&store.read_session_events(first.id, between, 1000).unwrap()),
        sequences(&expected[3..])
    );
    assert!(
        store
            .read_session_events(first.id, expected[4].sequence, 1000)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .read_session_events(second.id, 0, 1000)
            .unwrap()
            .iter()
            .all(|event| event.session_id == second.id)
    );
}

#[test]
fn session_event_pages_refuse_unknown_chats_and_oversized_limits() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, "known");
    assert!(matches!(
        store.read_session_events(SessionId::new(), 0, 10),
        Err(StoreError::NotFound {
            kind: "session",
            ..
        })
    ));
    assert!(matches!(
        store.session_head(SessionId::new()),
        Err(StoreError::NotFound {
            kind: "session",
            ..
        })
    ));
    assert!(matches!(
        store.read_session_events(session.id, 0, u32::MAX),
        Err(StoreError::Invalid(_))
    ));
}

#[test]
fn session_event_pages_stop_at_the_page_byte_limit() {
    let mut store = Store::in_memory().unwrap();
    let session = create(&mut store, "large");
    let other = create(&mut store, "other");
    let text = "x".repeat(200_000);
    for _ in 0..24 {
        append(&mut store, &session, &text);
        append(&mut store, &other, "between");
    }
    let mut cursor = 0;
    let mut received = Vec::new();
    loop {
        let page = store.read_session_events(session.id, cursor, 1000).unwrap();
        if page.is_empty() {
            break;
        }
        assert!(serde_json::to_vec(&page).unwrap().len() <= MAX_PAGE_BYTES);
        cursor = page.last().unwrap().sequence;
        received.extend(page);
    }
    let mut expected = Vec::new();
    let mut cursor = 0;
    loop {
        let page = store.read_events(cursor, 1000).unwrap();
        let Some(last) = page.last() else { break };
        cursor = last.sequence;
        expected.extend(
            page.into_iter()
                .filter(|event| event.session_id == session.id),
        );
    }
    assert!(expected.len() > 24);
    assert_eq!(sequences(&received), sequences(&expected));
    assert!(
        store
            .read_session_events(session.id, 0, 1000)
            .unwrap()
            .len()
            < expected.len(),
        "one page cannot hold every large event"
    );
}

#[test]
fn session_heads_name_the_chats_later_commits_touched() {
    let mut store = Store::in_memory().unwrap();
    let first = create(&mut store, "first");
    let second = create(&mut store, "second");
    let third = create(&mut store, "third");
    assert_eq!(
        store.session_head(first.id).unwrap(),
        store
            .read_session_events(first.id, 0, 1000)
            .unwrap()
            .last()
            .unwrap()
            .sequence
    );
    let cursor = store.last_event_sequence().unwrap();
    assert!(store.session_heads_since(cursor).unwrap().is_empty());

    let renamed = execute(&mut store, rename(&first, 0, "renamed"));
    let appended = append(&mut store, &third, "hello");
    let mut heads = store.session_heads_since(cursor).unwrap();
    heads.sort_by_key(|(_, head)| *head);
    assert_eq!(
        heads,
        [
            (first.id, renamed.last_event),
            (third.id, appended.last_event)
        ]
    );
    assert_eq!(store.session_head(first.id).unwrap(), renamed.last_event);
    assert_eq!(store.session_head(third.id).unwrap(), appended.last_event);
    assert!(store.session_head(second.id).unwrap() <= cursor);
    assert_eq!(
        store.session_heads_since(renamed.last_event).unwrap(),
        [(third.id, appended.last_event)]
    );
    assert!(
        store
            .session_heads_since(store.last_event_sequence().unwrap())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_rolled_back_commit_gives_its_sequence_to_the_next_chat_that_commits() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let rolled_back = create(&mut store, "rolled back");
    let committed = create(&mut store, "committed");
    let cursor = store.last_event_sequence().unwrap();
    let request = CommandRequest::new(rename(&rolled_back, 0, "never saved"));
    let fault = Connection::open(&path).unwrap();
    fault
        .execute_batch(&format!(
            "CREATE TRIGGER fail_receipt BEFORE INSERT ON commands WHEN NEW.id = '{}' \
             BEGIN SELECT RAISE(ABORT, 'injected receipt failure'); END;",
            request.id
        ))
        .unwrap();
    // The rename inserts its event before the receipt fails, then rolls back.
    assert!(store.execute(&request, 1000).is_err());
    assert_eq!(store.last_event_sequence().unwrap(), cursor);
    assert!(store.session_heads_since(cursor).unwrap().is_empty());
    fault.execute_batch("DROP TRIGGER fail_receipt;").unwrap();

    let renamed = execute(&mut store, rename(&committed, 0, "saved"));
    assert_eq!(
        renamed.first_event,
        cursor + 1,
        "the commit reuses the rolled-back number"
    );
    assert_eq!(
        store.session_heads_since(cursor).unwrap(),
        [(committed.id, renamed.last_event)]
    );
    assert!(store.session_head(rolled_back.id).unwrap() <= cursor);
}
