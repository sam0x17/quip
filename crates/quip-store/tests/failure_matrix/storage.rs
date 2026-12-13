use quip_store::{BlobStore, CommandDisposition, Store, StoreError};
use quip_test_support::{
    dirs::RuntimeDirs,
    fault::{Action, Errno, FaultPlan},
    journal::integrity,
};
use quip_types::*;
use std::{fs, io};

#[test]
fn sqlite_full_rejects_the_command_atomically_and_recovers_after_space_returns() {
    let dirs = RuntimeDirs::new("sqlite");
    let db = dirs.state.join("journal.sqlite3");
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    let mut store = Store::open(&db).unwrap();
    store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: session_id,
                branch_id,
                parent_id: None,
                cwd: dirs.cwd.to_str().unwrap().into(),
                name: "initial".into(),
                environment: None,
                tools: None,
            }),
            1,
        )
        .unwrap();
    drop(store);
    let scope = FaultPlan::new()
        .at("journal.max_page_count", Action::Param(8))
        .scoped(&db)
        .install();
    let mut store = Store::open(&db).unwrap();
    let mut failed = None;
    for revision in 0..16 {
        let before = store.check_consistency().unwrap();
        let history = store.read_branch(branch_id, None, 100).unwrap();
        let branch = store.get_branch(branch_id).unwrap();
        let request = CommandRequest::new(Command::AppendNode {
            id: NodeId::new(),
            session_id,
            branch_id,
            expected_revision: revision,
            lease: None,
            consume_mail: None,
            payload: NodePayload::Message(Message::text(Role::User, "x".repeat(8192))),
        });
        if let Err(error) = store.execute(&request, 2) {
            assert!(error.is_storage_full(), "{error}");
            assert_eq!(error.code(), ErrorCode::Internal);
            assert_eq!(store.check_consistency().unwrap(), before);
            assert!(store.replay_command(&request).unwrap().is_none());
            assert_eq!(store.get_branch(branch_id).unwrap(), branch);
            assert_eq!(store.read_branch(branch_id, None, 100).unwrap(), history);
            assert_eq!(store.last_event_sequence().unwrap(), before.events);
            failed = Some(request);
            break;
        }
    }
    let failed = failed.expect("SQLite did not reach the injected page cap");
    drop(store);
    drop(scope);
    integrity(&db).unwrap();
    let mut store = Store::open(&db).unwrap();
    let applied = store.execute_with_disposition(&failed, 3).unwrap();
    assert_eq!(applied.disposition, CommandDisposition::Applied);
    let repeated = store.execute_with_disposition(&failed, 4).unwrap();
    assert_eq!(repeated.disposition, CommandDisposition::Replayed);
    assert_eq!(repeated.outcome, applied.outcome);
    assert_eq!(
        store.check_consistency().unwrap().events,
        applied.outcome.last_event
    );
}

#[test]
fn blob_enospc_publishes_nothing_and_retry_succeeds() {
    for (point, errno) in [
        ("blob.write.data", Errno::Enospc),
        ("blob.write.before_publish", Errno::Edquot),
    ] {
        let dirs = RuntimeDirs::new("blob");
        let path = dirs.state.join("blobs");
        let blobs = BlobStore::open(&path).unwrap();
        let bytes = b"abc";
        let guard = FaultPlan::new()
            .at(point, Action::Error(errno))
            .scoped(&path)
            .install();
        let error = blobs.put(bytes.as_slice(), "text/plain", 100).unwrap_err();
        assert!(error.is_storage_full(), "{error}");
        assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
        drop(guard);
        let saved = blobs.put(bytes.as_slice(), "text/plain", 100).unwrap();
        assert_eq!(
            saved.sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(blobs.read_range(&saved, 0, bytes.len()).unwrap(), bytes);
        assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
    }
    assert!(!StoreError::Io(io::Error::from_raw_os_error(Errno::Eio.raw())).is_storage_full());
}
