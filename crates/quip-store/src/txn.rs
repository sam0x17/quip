//! Fault points at SQLite's durability boundary for journal writers.

use crate::Result;
use quip_types::fault;
use rusqlite::Transaction;
use std::path::Path;

/// An error before commit drops the live transaction and rolls back. An
/// error after commit loses the acknowledgement of an already durable write.
pub(crate) fn commit(tx: Transaction<'_>, kind: &str, scope: Option<&Path>) -> Result<()> {
    if let Some(error) = fault::io("journal.commit.before", Some(kind), scope) {
        return Err(error.into());
    }
    tx.commit()?;
    if let Some(error) = fault::io("journal.commit.after", Some(kind), scope) {
        return Err(error.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{CommandDisposition, Store, StoreError, schema};
    use quip_types::fault::{Action, Errno, FaultPlan};
    use quip_types::*;

    fn create() -> CommandRequest {
        CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: "/project".into(),
            name: "test".into(),
            environment: None,
            tools: None,
        })
    }

    #[test]
    fn only_matching_writes_count_and_a_failed_commit_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("a");
        let guard = FaultPlan::new()
            .at(
                "journal.commit.before/create_session",
                Action::Error(Errno::Eio),
            )
            .on_hit(2)
            .scoped(&db)
            .install();
        let mut store = Store::open(&db).unwrap();
        let request = create();
        assert_eq!(
            request.command.name(),
            serde_json::to_value(&request.command).unwrap()["type"]
        );
        Store::open(dir.path().join("b"))
            .unwrap()
            .execute(&request, 1)
            .unwrap();
        Store::in_memory().unwrap().execute(&request, 1).unwrap();
        store.execute(&create(), 1).unwrap();
        let cursor = store.last_event_sequence().unwrap();
        assert!(matches!(store.execute(&request, 2), Err(StoreError::Io(_))));
        assert_eq!(guard.hits("journal.commit.before"), 2);
        assert_eq!(store.last_event_sequence().unwrap(), cursor);
        assert_eq!(store.replay_command(&request).unwrap(), None);
        assert_eq!(
            store
                .execute_with_disposition(&request, 3)
                .unwrap()
                .disposition,
            CommandDisposition::Applied
        );
    }

    #[test]
    fn lost_acknowledgement_survives_reopen_and_replays() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("journal");
        let request = create();
        let guard = FaultPlan::new()
            .at(
                "journal.commit.after/create_session",
                Action::Error(Errno::Eio),
            )
            .scoped(&db)
            .install();
        assert!(matches!(
            Store::open(&db).unwrap().execute(&request, 1),
            Err(StoreError::Io(_))
        ));
        assert_eq!(guard.hits("journal.commit.after"), 1);
        drop(guard);
        let mut store = Store::open(&db).unwrap();
        let saved = store.replay_command(&request).unwrap().unwrap();
        let replay = store.execute_with_disposition(&request, 2).unwrap();
        assert_eq!(replay.disposition, CommandDisposition::Replayed);
        assert_eq!(replay.outcome, saved);
        assert_eq!(store.last_event_sequence().unwrap(), saved.last_event);
    }

    #[test]
    fn a_failed_archive_rolls_back_its_schema_step() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("journal");
        let mut store = Store::open(&db).unwrap();
        let CommandResult::Session(chat) = store.execute(&create(), 1).unwrap().result else {
            panic!()
        };
        let version = schema::version(&store.connection).unwrap();
        assert!(version < schema::ARCHIVE_SCHEMA_VERSION);
        let archive = CommandRequest::new(Command::ArchiveSession {
            session_id: chat.id,
            expected_revision: chat.metadata_revision,
        });
        let guard = FaultPlan::new()
            .at(
                "journal.commit.before/archive_session",
                Action::Error(Errno::Eio),
            )
            .scoped(&db)
            .install();
        assert!(matches!(store.execute(&archive, 2), Err(StoreError::Io(_))));
        drop(guard);
        drop(store);
        let mut store = Store::open(&db).unwrap();
        assert_eq!(schema::version(&store.connection).unwrap(), version);
        assert_eq!(store.get_session(chat.id).unwrap(), chat);
        store.execute(&archive, 3).unwrap();
        assert_eq!(
            schema::version(&store.connection).unwrap(),
            schema::ARCHIVE_SCHEMA_VERSION
        );
    }

    #[test]
    fn recovery_retries_only_a_rolled_back_fence() {
        for (side, retried) in [("before", true), ("after", false)] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("journal");
            let mut store = Store::open(&db).unwrap();
            let CommandResult::Session(chat) = store.execute(&create(), 1).unwrap().result else {
                panic!()
            };
            let id = RunId::new();
            store
                .execute(
                    &CommandRequest::new(Command::BeginRun {
                        id,
                        session_id: chat.id,
                        branch_id: chat.active_branch,
                    }),
                    2,
                )
                .unwrap();
            let run = store.get_run(id).unwrap();
            let guard = FaultPlan::new()
                .at(
                    &format!("journal.commit.{side}/recover.interrupted"),
                    Action::Error(Errno::Eio),
                )
                .scoped(&db)
                .install();
            assert!(matches!(
                store.recover_interrupted(3),
                Err(StoreError::Io(_))
            ));
            drop(guard);
            drop(store);
            let mut store = Store::open(&db).unwrap();
            assert_eq!(
                store.recover_interrupted(4).unwrap().len(),
                usize::from(retried)
            );
            let recovered = store.get_run(id).unwrap();
            assert_eq!(recovered.state, RunState::Interrupted);
            assert_eq!(recovered.epoch, run.epoch + 1);
        }
    }
}
