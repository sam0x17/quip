//! Display-only filtering for the parent's /agents list.

use super::*;
use std::collections::HashSet;

// A finished assignment can still run a one-turn answer without changing
// its revision. Only a running or waiting turn is live. A failed
// assignment may keep an interrupted or blocked run for recovery.
macro_rules! clearable {
    () => {
        "a.state IN ('complete','failed','cancelled')
         AND NOT EXISTS (SELECT 1 FROM runs r WHERE r.session_id = a.id
                         AND r.state NOT IN ('completed','cancelled')
                         AND r.state IN ('running','waiting'))"
    };
}

impl Store {
    /// Upper bound for one chat's saved list of cleared assignments.
    pub const MAX_CLEARED_AGENTS: usize = 65_536;

    /// All direct assignments that can be hidden now, in agent ID order.
    /// Refuse a partial clear if a chat has more than the saved list can hold.
    pub fn clearable_agents(&self, parent: SessionId) -> Result<Vec<(AgentId, Revision)>> {
        session(&self.connection, parent)?;
        if !schema_available(&self.connection)? {
            return Ok(Vec::new());
        }
        let mut stmt = self.connection.prepare_cached(concat!(
            "SELECT a.id, a.revision FROM agents a WHERE a.parent_id = ?1 AND ",
            clearable!(),
            " ORDER BY a.id LIMIT ?2"
        ))?;
        let mut rows = stmt.query(params![
            parent.to_string(),
            Self::MAX_CLEARED_AGENTS as i64 + 1
        ])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            check_count(result.len() + 1)?;
            result.push(marker(row)?);
        }
        Ok(result)
    }

    /// Page direct assignments for display. A saved marker only hides the
    /// same revision while it remains finished and has no live run.
    pub fn listed_agents(
        &self,
        parent: SessionId,
        after: Option<AgentId>,
        limit: u32,
        cleared: &[(AgentId, Revision)],
    ) -> Result<Vec<AgentRecord>> {
        if cleared.is_empty() {
            return self.list_agents(parent, after, limit);
        }
        query_limit(limit)?;
        check_count(cleared.len())?;
        let snapshot = self.connection.unchecked_transaction()?;
        session(&snapshot, parent)?;
        if limit == 0 || !schema_available(&snapshot)? {
            return Ok(Vec::new());
        }

        // The full marker list can exceed SQLite's value size limit. Match
        // it in memory, then read only one page of records in this snapshot.
        let cleared: HashSet<_> = cleared.iter().copied().collect();
        let mut stmt = snapshot.prepare_cached(concat!(
            "SELECT a.id, a.revision, ",
            clearable!(),
            " FROM agents a WHERE a.parent_id = ?1 AND a.id > ?2 ORDER BY a.id"
        ))?;
        let mut rows = stmt.query(params![
            parent.to_string(),
            after.map(|id| id.to_string()).unwrap_or_default()
        ])?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next()? {
            let key = marker(row)?;
            if row.get::<_, bool>(2)? && cleared.contains(&key) {
                continue;
            }
            ids.push(key.0);
            if ids.len() == limit as usize {
                break;
            }
        }
        page_records(
            &snapshot,
            "SELECT record FROM agents WHERE parent_id = ?1
             AND id IN (SELECT value FROM json_each(?2)) ORDER BY id",
            params![parent.to_string(), json(&ids)?],
        )
    }
}

fn marker(row: &rusqlite::Row<'_>) -> Result<(AgentId, Revision)> {
    let id = row
        .get::<_, String>(0)?
        .parse()
        .map_err(|_| StoreError::Corrupt("invalid agent ID".into()))?;
    Ok((id, read_u64(row, 1)?))
}

fn check_count(count: usize) -> Result<()> {
    if count > Store::MAX_CLEARED_AGENTS {
        return Err(StoreError::Invalid(format!(
            "Cannot clear more than {} agents in one chat.",
            Store::MAX_CLEARED_AGENTS
        )));
    }
    Ok(())
}
