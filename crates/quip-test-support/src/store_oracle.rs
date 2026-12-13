//! Match wire acknowledgements against the journal after a daemon failure.

use quip_store::{CommandDisposition, Store};
use quip_types::{CommandId, CommandOutcome, CommandRequest};
use std::{collections::HashMap, path::Path};

/// Check the original database before opening it for recovery.
pub fn consistent(db: &Path) {
    Store::check_journal(db).expect("consistent journal");
}

/// Requests that crossed the client boundary. Keep the sent payload so a
/// replay also enforces the command ID's association with its original hash.
#[derive(Default)]
pub struct AckLedger {
    entries: HashMap<CommandId, (CommandRequest, Option<CommandOutcome>)>,
}

impl AckLedger {
    pub fn sent(&mut self, request: &CommandRequest) {
        let (original, _) = self
            .entries
            .entry(request.id)
            .or_insert_with(|| (request.clone(), None));
        assert!(
            original == request,
            "request ID reused with a different command"
        );
    }

    pub fn acknowledged(&mut self, outcome: &CommandOutcome) {
        let (_, previous) = self
            .entries
            .get_mut(&outcome.command_id)
            .expect("unsent command");
        assert!(
            previous.as_ref().is_none_or(|reply| reply == outcome),
            "reply changed on replay"
        );
        *previous = Some(outcome.clone());
    }

    /// A successful receipt must survive a restart and replay verbatim.
    pub fn assert_replays(&self, store: &mut Store) {
        for (request, ack) in self.entries.values() {
            if let Some(ack) = ack {
                // Never apply a command that should already be present.
                assert!(
                    store.replay_command(request).unwrap().as_ref() == Some(ack),
                    "missing or changed acknowledgement for {}",
                    request.id
                );
                let result = store.execute_with_disposition(request, 0).unwrap();
                assert_eq!(result.disposition, CommandDisposition::Replayed);
                assert!(
                    result.outcome == *ack,
                    "replayed outcome changed for {}",
                    request.id
                );
            }
        }
    }

    /// Unacknowledged commands can have no receipt or one durable receipt.
    /// The commands primary key enforces uniqueness. Read both the hash and
    /// event range without applying a potentially absent command.
    pub fn assert_at_most_once(&self, store: &Store) {
        let report = store.check_consistency().unwrap();
        for (request, ack) in self.entries.values() {
            if ack.is_none()
                && let Some(receipt) = store.replay_command(request).unwrap()
            {
                assert_eq!(receipt.command_id, request.id);
                assert!(receipt.last_event <= report.events);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{BranchId, Command, SessionId};

    fn new_chat() -> CommandRequest {
        CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: "/fixture".into(),
            name: "test".into(),
            environment: None,
            tools: None,
        })
    }

    #[test]
    fn missing_and_lost_acknowledgements_do_not_create_or_repeat_commands() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("journal.db");
        let mut ledger = AckLedger::default();
        let mut store = Store::open(&db).unwrap();
        let [acked, lost, missing] = [new_chat(), new_chat(), new_chat()];
        for request in [&acked, &lost, &missing] {
            ledger.sent(request);
        }
        ledger.acknowledged(&store.execute(&acked, 1).unwrap());
        store.execute(&lost, 2).unwrap();
        let before = store.check_consistency().unwrap();
        drop(store);
        consistent(&db);
        let mut store = Store::open(&db).unwrap();
        ledger.assert_at_most_once(&store);
        ledger.assert_replays(&mut store);
        assert_eq!(store.check_consistency().unwrap(), before);
        assert_eq!(store.replay_command(&missing).unwrap(), None);
    }
}
