//! Incremental counts for the chat picker. Every insert appends to the
//! journal's ordinal sequence. The nodes table forbids changes and deletes,
//! so even a writer on another connection can only extend the counted prefix.
//! Keep the counts local to this Store. Never retain message text, or reuse
//! mutable state such as a running shell, a goal or unread mail.

use crate::{Result, read_u64};
use quip_types::SessionId;
use rusqlite::{Transaction, params};
use std::{cell::RefCell, collections::HashMap};

// Room for two full 4,096-chat listings, so a new chat at the top of a
// full picker does not cause an immediate rescan of every other chat.
const MAX_ENTRIES: usize = 8192;

#[derive(Clone, Copy, Default)]
struct Counts {
    through: i64,
    messages: u64,
    shell: bool,
}

#[derive(Default)]
pub(super) struct Cache(RefCell<HashMap<SessionId, Counts>>);

impl Cache {
    pub(super) fn read(&self, snapshot: &Transaction<'_>, id: SessionId) -> Result<(u64, bool)> {
        let mut counts = self.0.borrow().get(&id).copied().unwrap_or_default();
        // The session index orders nodes across all branches. Advance
        // past non-message rows too, even when neither count changes.
        let (through, messages, shell): (Option<i64>, u64, bool) = snapshot
            .prepare_cached(
                "SELECT MAX(ordinal),
                        COUNT(*) FILTER (WHERE kind = 'message'),
                        COUNT(*) FILTER (WHERE kind = 'user_shell') > 0
                 FROM (SELECT ordinal, json_extract(record, '$.payload.type') AS kind
                       FROM nodes WHERE session_id = ?1 AND ordinal > ?2)",
            )?
            .query_row(params![id.to_string(), counts.through], |row| {
                Ok((row.get(0)?, read_u64(row, 1)?, row.get(2)?))
            })?;
        if let Some(through) = through {
            counts.through = through;
            counts.messages += messages;
            counts.shell |= shell;
            let mut cache = self.0.borrow_mut();
            if cache.len() == MAX_ENTRIES && !cache.contains_key(&id) {
                cache.clear();
            }
            cache.insert(id, counts);
        }
        Ok((counts.messages, counts.shell))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_survive_eviction_without_recounting_a_warm_prefix() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE nodes(ordinal INTEGER PRIMARY KEY, session_id TEXT, record TEXT);",
        )
        .unwrap();
        let cache = Cache::default();
        let first = SessionId::new();
        let next = SessionId::new();
        let snapshot = db.transaction().unwrap();
        snapshot
            .execute(
                "INSERT INTO nodes(session_id, record) VALUES
              (?1, json_object('payload',json_object('type','message'))),
              (?2, json_object('payload',json_object('type','user_shell')))",
                params![first.to_string(), next.to_string()],
            )
            .unwrap();
        assert_eq!(cache.read(&snapshot, first).unwrap(), (1, false));
        assert_eq!(cache.read(&snapshot, first).unwrap(), (1, false));
        assert_eq!(cache.0.borrow()[&first].through, 1);
        cache
            .0
            .borrow_mut()
            .extend((1..MAX_ENTRIES).map(|_| (SessionId::new(), Counts::default())));
        assert_eq!(cache.read(&snapshot, next).unwrap(), (0, true));
        assert_eq!(cache.0.borrow().len(), 1);
        assert_eq!(cache.read(&snapshot, first).unwrap(), (1, false));
    }
}
