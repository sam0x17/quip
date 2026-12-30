use super::*;

const SELECT_HEAD: &str = "SELECT r.record FROM goal_heads AS g JOIN goal_revisions AS r
    ON r.goal_id = g.id AND r.revision = g.revision";

impl Store {
    pub fn get_goal(&self, id: GoalId) -> Result<GoalRecord> {
        get_goal(&self.connection, id)
    }

    pub fn active_goal(&self, session_id: SessionId) -> Result<Option<GoalRecord>> {
        active_goal(&self.connection, session_id)
    }

    /// The historical goal with the newest revision event in this session.
    pub fn latest_historical_goal(&self, session_id: SessionId) -> Result<Option<GoalRecord>> {
        Ok(one_revision(
            &self.connection,
            &format!(
                "{SELECT_HEAD} WHERE g.session_id = ?1 AND g.slot = 'history'
                 ORDER BY r.event_sequence DESC LIMIT 1"
            ),
            [session_id.to_string()],
        )?
        .map(|revision| revision.goal))
    }

    pub fn next_queued_goal(&self, session_id: SessionId) -> Result<Option<GoalRecord>> {
        next_queued_goal(&self.connection, session_id)
    }

    pub fn goal_revision(&self, id: GoalId, revision: Revision) -> Result<GoalRevision> {
        goal_revision(&self.connection, id, revision)
    }

    /// All current goals for a session, including queued and historical goals.
    /// Advance from the last returned ID until the next page is empty.
    pub fn list_goals(
        &self,
        session_id: SessionId,
        after: Option<GoalId>,
        limit: u32,
    ) -> Result<Vec<GoalRecord>> {
        query_limit(limit)?;
        revisions(
            &self.connection,
            &format!("{SELECT_HEAD} WHERE g.session_id = ?1 AND g.id > ?2 ORDER BY g.id LIMIT ?3"),
            params![session_id.to_string(), id_cursor(after), limit],
        )
    }

    /// Timed or immediately runnable goals, in exclusive `(wake_at, id)`
    /// cursor order. The caller revalidates the goal and CAS before claiming.
    pub fn ready_goals(
        &self,
        now: TimestampMs,
        after: Option<GoalWakeCursor>,
        limit: u32,
    ) -> Result<Vec<GoalRecord>> {
        query_limit(limit)?;
        let (time, id) = if let Some(cursor) = after {
            (sql_integer(cursor.wake_at)?, cursor.id.to_string())
        } else {
            (-1, String::new())
        };
        revisions(
            &self.connection,
            &format!(
                "{SELECT_HEAD} WHERE g.wake_at <= ?1 AND (g.wake_at, g.id) > (?2, ?3)
                 ORDER BY g.wake_at, g.id LIMIT ?4"
            ),
            params![sql_integer(now)?, time, id, limit],
        )
    }

    /// This deadline may already have passed. Active attempts and event-driven
    /// waits are excluded.
    pub fn next_goal_wake(&self) -> Result<Option<TimestampMs>> {
        if !schema_available(&self.connection)? {
            return Ok(None);
        }
        Ok(self
            .connection
            .query_row(
                "SELECT wake_at FROM goal_heads WHERE wake_at IS NOT NULL ORDER BY wake_at LIMIT 1",
                [],
                |row| read_u64(row, 0),
            )
            .optional()?)
    }

    pub fn active_goals(&self, after: Option<GoalId>, limit: u32) -> Result<Vec<GoalRecord>> {
        query_limit(limit)?;
        revisions(
            &self.connection,
            &format!("{SELECT_HEAD} WHERE g.slot = 'active' AND g.id > ?1 ORDER BY g.id LIMIT ?2"),
            params![id_cursor(after), limit],
        )
    }

    /// Chats with a queued goal but no active goal. Restart recovery still
    /// checks for a turn or unresolved effects before promoting the head.
    pub fn unclaimed_goal_queues(
        &self,
        after: Option<SessionId>,
        limit: u32,
    ) -> Result<Vec<SessionId>> {
        query_limit(limit)?;
        if !schema_available(&self.connection)? {
            return Ok(Vec::new());
        }
        page_records(
            &self.connection,
            "SELECT json_quote(q.session_id) FROM goal_heads q
             WHERE q.slot = 'queued' AND q.session_id > ?1
               AND NOT EXISTS (SELECT 1 FROM goal_heads a
                               WHERE a.session_id = q.session_id AND a.slot = 'active')
             GROUP BY q.session_id ORDER BY q.session_id LIMIT ?2",
            params![after.map(|id| id.to_string()).unwrap_or_default(), limit],
        )
    }

    /// Outstanding attempts for startup reconciliation, including attempts
    /// whose goals were paused or cancelled before their executors settled.
    pub fn goal_attempts(&self, after: Option<GoalId>, limit: u32) -> Result<Vec<GoalRecord>> {
        query_limit(limit)?;
        revisions(
            &self.connection,
            &format!(
                "{SELECT_HEAD} WHERE g.attempt_run_id IS NOT NULL AND g.id > ?1 ORDER BY g.id LIMIT ?2"
            ),
            params![id_cursor(after), limit],
        )
    }
}

fn id_cursor(id: Option<GoalId>) -> String {
    id.map_or_else(String::new, |id| id.to_string())
}

fn missing_goal(id: GoalId) -> StoreError {
    StoreError::NotFound {
        kind: "goal",
        id: id.to_string(),
    }
}

pub(super) fn goal_revision(
    c: &Connection,
    id: GoalId,
    revision: Revision,
) -> Result<GoalRevision> {
    one_revision(
        c,
        "SELECT record FROM goal_revisions WHERE goal_id = ?1 AND revision = ?2",
        params![id.to_string(), sql_integer(revision)?],
    )?
    .ok_or_else(|| missing_goal(id))
}

pub(super) fn get_goal(c: &Connection, id: GoalId) -> Result<GoalRecord> {
    one_revision(
        c,
        &format!("{SELECT_HEAD} WHERE g.id = ?1"),
        [id.to_string()],
    )?
    .map(|revision| revision.goal)
    .ok_or_else(|| missing_goal(id))
}

pub(super) fn active_goal(c: &Connection, session: SessionId) -> Result<Option<GoalRecord>> {
    Ok(one_revision(
        c,
        &format!("{SELECT_HEAD} WHERE g.session_id = ?1 AND g.slot = 'active'"),
        [session.to_string()],
    )?
    .map(|revision| revision.goal))
}

pub(super) fn next_queued_goal(c: &Connection, session: SessionId) -> Result<Option<GoalRecord>> {
    Ok(one_revision(
        c, &format!("{SELECT_HEAD} WHERE g.session_id = ?1 AND g.slot = 'queued' ORDER BY g.queue_order LIMIT 1"),
        [session.to_string()],
    )?.map(|revision| revision.goal))
}

fn one_revision(c: &Connection, sql: &str, params: impl Params) -> Result<Option<GoalRevision>> {
    if !schema_available(c)? {
        return Ok(None);
    }
    let row: Option<String> = c
        .prepare_cached(sql)?
        .query_row(params, |row| row.get(0))
        .optional()?;
    row.map(|value| {
        check_record(&value)?;
        Ok(serde_json::from_str(&value)?)
    })
    .transpose()
}

fn revisions(c: &Connection, sql: &str, params: impl Params) -> Result<Vec<GoalRecord>> {
    if !schema_available(c)? {
        return Ok(Vec::new());
    }
    Ok(page_records::<GoalRevision>(c, sql, params)?
        .into_iter()
        .map(|revision| revision.goal)
        .collect())
}
