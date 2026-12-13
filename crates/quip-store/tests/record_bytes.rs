//! The record-bytes counter the daemon's performance trace reads around
//! each journal job (performance design 4.11).

use quip_store::{Store, record_bytes_read};
use quip_types::*;
use rusqlite::{Connection, params};

fn execute(store: &mut Store, command: Command) -> CommandResult {
    store
        .execute(&CommandRequest::new(command), 1000)
        .unwrap()
        .result
}

fn stored(connection: &Connection, table: &str, id: String) -> usize {
    connection
        .query_row(
            &format!("SELECT record FROM {table} WHERE id = ?1"),
            params![id],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
        .len()
}

#[test]
fn a_branch_page_counts_its_branch_and_node_records_on_the_reading_thread() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    let mut store = Store::open(&path).unwrap();
    let CommandResult::Session(session) = execute(
        &mut store,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: "/synthetic/project".into(),
            name: "counted".into(),
            environment: None,
            tools: None,
        },
    ) else {
        panic!("expected a session");
    };
    let branch = session.active_branch;
    for index in 0..40 {
        let revision = store.get_branch(branch).unwrap().context_revision;
        execute(
            &mut store,
            Command::AppendNode {
                session_id: session.id,
                branch_id: branch,
                expected_revision: revision,
                id: NodeId::new(),
                payload: NodePayload::Message(Message::text(
                    Role::User,
                    format!("message {index} {}", "x".repeat(index * 37)),
                )),
                lease: None,
                consume_mail: None,
            },
        );
    }

    let before = record_bytes_read();
    let page = store.read_branch(branch, None, 25).unwrap();
    let counted = record_bytes_read().wrapping_sub(before);
    assert_eq!(page.len(), 25);

    let connection = Connection::open(&path).unwrap();
    let expected = stored(&connection, "branches", branch.to_string())
        + page
            .iter()
            .map(|node| stored(&connection, "nodes", node.id.to_string()))
            .sum::<usize>();
    assert_eq!(counted, expected as u64);

    // Another thread's reads leave this thread's count alone.
    drop(store);
    let here = record_bytes_read();
    let elsewhere = std::thread::spawn(move || {
        let store = Store::open(&path).unwrap();
        let before = record_bytes_read();
        store.read_branch(branch, None, 25).unwrap();
        record_bytes_read().wrapping_sub(before)
    })
    .join()
    .unwrap();
    assert_eq!(elsewhere, counted);
    assert_eq!(record_bytes_read(), here);
}
