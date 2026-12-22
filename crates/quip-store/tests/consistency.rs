//! Deliberately damage isolated journals after the writer has closed them.

use quip_store::{Store, StoreError};
use quip_types::*;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

fn execute(store: &mut Store, command: Command) {
    store.execute(&CommandRequest::new(command), 123).unwrap();
}

fn seed(db: &Path, current: bool) {
    let mut store = Store::open(db).unwrap();
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    execute(
        &mut store,
        Command::CreateSession {
            id: session_id,
            branch_id,
            parent_id: None,
            cwd: "/fixture".into(),
            name: "private fixture name".into(),
            environment: None,
            tools: None,
        },
    );
    let payload = if current {
        let blob = BlobRef {
            sha256: "a".repeat(64),
            byte_length: 8,
            media_type: SECTION_MEDIA_TYPE.into(),
        };
        NodePayload::SystemPatch(SystemPatch {
            sections: vec![("fixture".into(), Some(SectionText::Blob { blob }))],
            ..Default::default()
        })
    } else {
        NodePayload::Message(Message::text(Role::User, "private fixture body"))
    };
    execute(
        &mut store,
        Command::AppendNode {
            session_id,
            branch_id,
            expected_revision: 0,
            id: NodeId::new(),
            payload,
            lease: None,
            consume_mail: None,
        },
    );
    let run_id = RunId::new();
    execute(
        &mut store,
        Command::BeginRun {
            id: run_id,
            session_id,
            branch_id,
        },
    );
    let run = store.get_run(run_id).unwrap();
    execute(
        &mut store,
        Command::PrepareTool {
            lease: run.lease(),
            id: ToolInvocationId::new(),
            call_id: "one".into(),
            name: "fixture".into(),
            arguments: serde_json::json!({}),
            effect: EffectKind::Mutating,
        },
    );
    if current {
        // The blob advanced to step 19. Apply the remaining migrations to
        // the fixture without adding a goal, turn or command receipt.
        assert_eq!(store.check_consistency().unwrap().schema_version, 19);
        drop(store);
        let connection = Connection::open(db).unwrap();
        connection
            .execute_batch(include_str!("../src/goal_inputs.sql"))
            .unwrap();
        connection
            .execute_batch(include_str!("../src/queued_bodies.sql"))
            .unwrap();
        connection
            .execute_batch(include_str!("../src/agents/timers.sql"))
            .unwrap();
        connection
            .execute_batch(include_str!("../src/foreign_import/antigravity.sql"))
            .unwrap();
        connection
            .execute_batch(include_str!("../src/agents/wake_timers.sql"))
            .unwrap();
        connection.pragma_update(None, "user_version", 24).unwrap();
        drop(connection);
        store = Store::open(db).unwrap();
    }
    let report = store.check_consistency().unwrap();
    assert_eq!(report.receipts, 4);
    assert_eq!(
        report.schema_version,
        if current {
            quip_store::SCHEMA_VERSION
        } else {
            1
        }
    );
}

#[test]
fn inspection_preserves_old_and_current_journal_bytes() {
    for current in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("journal");
        assert!(Store::check_journal(&db).is_err());
        assert!(!db.exists());
        seed(&db, current);
        let digest = || Sha256::digest(fs::read(&db).unwrap());
        let before = digest();
        let report = Store::check_journal(&db).unwrap();
        assert_eq!(report.receipts, 4);
        assert!(report.events >= 4);
        assert_eq!(digest(), before);
    }
}

#[test]
fn inspection_accepts_parent_aliases_but_refuses_a_link_in_place_of_the_journal() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("state");
    fs::create_dir(&directory).unwrap();
    let db = directory.join("journal");
    seed(&db, true);
    let alias = root.path().join("alias");
    symlink(&directory, &alias).unwrap();
    assert_eq!(
        Store::check_journal(&alias.join("journal"))
            .unwrap()
            .receipts,
        4
    );
    symlink(&db, directory.join("link")).unwrap();
    assert!(Store::check_journal(&alias.join("link")).is_err());
}

fn rejects(sql: &str, expected: &str) {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("journal");
    seed(&db, true);
    let connection = Connection::open(&db).unwrap();
    connection
        .execute_batch("PRAGMA foreign_keys=OFF; PRAGMA ignore_check_constraints=ON;")
        .unwrap();
    connection.execute_batch(sql).unwrap();
    assert!(connection.changes() > 0, "fixture had no effect");
    drop(connection);
    let error = Store::check_journal(&db).unwrap_err();
    assert!(
        matches!(&error, StoreError::Corrupt(reason) if reason.contains(expected)),
        "{error}"
    );
    assert!(!error.to_string().contains("private fixture"));
}

#[test]
fn rejects_gaps_even_when_receipt_bounds_still_exist() {
    rejects(
        "DROP TRIGGER events_no_delete; DELETE FROM events WHERE sequence=2",
        "noncontiguous",
    );
    rejects(
        "DROP TRIGGER events_no_delete; DELETE FROM events WHERE sequence=(SELECT max(sequence) FROM events)",
        "noncontiguous",
    );
}

#[test]
fn rejects_malformed_receipts_and_missing_historical_objects() {
    for field in ["first_event", "last_event"] {
        rejects(
            &format!("UPDATE commands SET outcome=json_set(outcome,'$.{field}',10000)"),
            "event range",
        );
    }
    for (kind, field) in [
        ("tool", "id"),
        ("run", "id"),
        ("run", "final_response"),
        ("node", "node.id"),
        ("node", "node.parent"),
        ("node", "branch.head"),
    ] {
        rejects(
            &format!(
                "UPDATE commands SET outcome=json_set(outcome,'$.result.data.{field}','{}')
            WHERE json_extract(outcome,'$.result.type')='{kind}'",
                NodeId::new()
            ),
            "missing record",
        );
    }
    rejects(
        "UPDATE commands SET outcome='{}'",
        "invalid command receipt",
    );
}

#[test]
fn rejects_invalid_references_and_inconsistent_branch_metadata() {
    // Keep the physical index intact but make its definition disagree with
    // its contents. This exercises SQLite's own b-tree checks independently
    // of the logical invariants and of how it handles CHECK constraints.
    rejects(
        "PRAGMA writable_schema=ON;
        UPDATE sqlite_schema SET sql='CREATE INDEX tools_run_state ON tools(run_id, call_id)'
          WHERE name='tools_run_state'",
        "integrity check",
    );
    rejects("UPDATE branches SET context_revision=0", "branch head");
    rejects("UPDATE tools SET run_id='missing'", "foreign key");
    rejects(
        "UPDATE branches SET record=json_set(record,'$.head',null)",
        "branch head",
    );
    rejects(
        "UPDATE tools SET state='settled', record=json_set(record,'$.result_node_id','missing')",
        "result node",
    );
    rejects(
        "DROP TRIGGER nodes_no_update; UPDATE nodes SET record=json_set(record,
        '$.payload.type','compaction','$.payload.data.source_revision',10000)",
        "checkpoint",
    );
}

#[test]
fn rejects_invalid_mailbox_cursors_and_executing_archived_chats() {
    for assignment in ["consumed=1", "delivered=1"] {
        rejects(
            &format!("UPDATE mailbox_cursors SET {assignment}"),
            "mailbox cursors out of order",
        );
    }
    rejects(
        "UPDATE mailbox_cursors SET read=1",
        "mailbox read cursor exceeds consumption",
    );
    rejects("UPDATE sessions SET archived=1", "archived chat");
}

#[test]
fn receipts_check_durable_references_inside_node_payloads() {
    let missing = NodeId::new();
    for payload in [
        NodePayload::ContextEdit {
            target: missing,
            replacement: None,
        },
        NodePayload::BranchSummary {
            from: missing,
            summary: "summary".into(),
        },
        NodePayload::ImportedMetadata(ImportedMetadata::Label {
            target: missing,
            label: None,
        }),
        NodePayload::Compaction {
            first_kept: Some(missing),
            summary: "summary".into(),
            source_revision: 0,
            system_checkpoint: Default::default(),
            controller_notes: None,
        },
        NodePayload::Compaction {
            first_kept: None,
            summary: "summary".into(),
            source_revision: 0,
            system_checkpoint: Default::default(),
            controller_notes: Some(CheckpointNotes {
                excerpted_mail: Some(missing),
                ..Default::default()
            }),
        },
        NodePayload::InterruptedAssistant {
            run_id: RunId::new(),
            content: vec![],
            model: None,
            usage: None,
            reason: "interruption".into(),
            partial_response: serde_json::Value::Null,
            failure: None,
        },
    ] {
        rejects(
            &format!(
                "UPDATE commands SET outcome=json_set(outcome,
                '$.result.data.node.payload',json('{}'))
                WHERE json_extract(outcome,'$.result.type')='node'",
                serde_json::to_string(&payload).unwrap()
            ),
            "missing record",
        );
    }
}
