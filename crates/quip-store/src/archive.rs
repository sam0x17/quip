//! Deleting a chat archives it. The transcript, runs, and tool records stay in
//! the journal so the chat can be restored; purging is a separate operation.
//!
//! A root chat and its delegated descendants are archived together. Work that
//! is executing refuses archival, while dormant runs and unfinished agents are
//! cancelled in the same transaction with the usual run-cancellation fencing.

use crate::*;

const DELETED_REASON: &str = "chat deleted";

impl Store {
    /// Archived root chats by descending `(updated_at, id)`, with the same
    /// cursor rules as [`Store::list_sessions_page`]. Delegated descendants
    /// are restored with their root and are therefore not listed.
    pub fn list_archived_sessions_page(
        &self,
        before: Option<SessionCursor>,
        limit: u32,
    ) -> Result<Vec<Session>> {
        query_limit(limit)?;
        match before {
            Some(cursor) => page_records(
                &self.connection,
                "SELECT record FROM sessions INDEXED BY sessions_recent WHERE archived = 1 AND parent_id IS NULL AND (updated_at, id) < (?1, ?2) ORDER BY updated_at DESC, id DESC LIMIT ?3",
                params![
                    sql_integer(cursor.updated_at)?,
                    cursor.id.to_string(),
                    limit
                ],
            ),
            None => page_records(
                &self.connection,
                "SELECT record FROM sessions INDEXED BY sessions_recent WHERE archived = 1 AND parent_id IS NULL ORDER BY updated_at DESC, id DESC LIMIT ?1",
                [limit],
            ),
        }
    }

    /// The chat and every delegated descendant that shares its root, root
    /// first. Archival and execution checks treat this family as one unit.
    pub fn session_family(&self, id: SessionId) -> Result<Vec<Session>> {
        let chat = session(&self.connection, id)?;
        family(&self.connection, chat.root_id, chat.archived)
    }

    /// Unfinished goals (active or queued) owned by any chat in the family.
    pub fn family_has_unfinished_goals(&self, id: SessionId) -> Result<bool> {
        if !goals::available(&self.connection)? {
            return Ok(false);
        }
        let chat = session(&self.connection, id)?;
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM goal_heads g JOIN sessions s ON s.id = g.session_id
             WHERE s.root_id = ?1 AND g.slot != 'history')",
            [chat.root_id.to_string()],
            |row| row.get(0),
        )?)
    }
}

fn family(c: &Connection, root: SessionId, archived: bool) -> Result<Vec<Session>> {
    records(
        c,
        "SELECT record FROM sessions WHERE root_id = ?1 AND archived = ?2
         ORDER BY parent_id IS NOT NULL, id",
        params![root.to_string(), archived],
    )
}

pub(super) fn archive(
    c: &Connection,
    steps: schema::Steps<'_>,
    id: SessionId,
    expected: Revision,
    now: TimestampMs,
) -> Result<CommandResult> {
    let root = session(c, id)?;
    if root.archived {
        return Err(StoreError::Conflict("This chat is already deleted.".into()));
    }
    if root.parent_id.is_some() {
        return Err(StoreError::Conflict(
            "This is a delegated agent chat. Delete its root chat instead.".into(),
        ));
    }
    commands::revision(root.metadata_revision, expected)?;
    let members = family(c, id, false)?;
    let mut dormant = Vec::new();
    for member in &members {
        let delegated = member.id != id;
        if let Some(run) = commands::live_run(c, member.id)? {
            if matches!(run.state, RunState::Running | RunState::Waiting) {
                return Err(StoreError::Busy(if delegated {
                    "A delegated agent in this chat is still working. Wait for it or stop it, then delete the chat.".into()
                } else {
                    "This chat is still working. Press Esc to stop it, then delete it.".into()
                }));
            }
            dormant.push(run);
        }
        if user_shell::running_in_session(c, member.id)? {
            return Err(StoreError::Busy(
                "A shell command in this chat is still running. Wait for it or press Esc to stop it, then delete the chat."
                    .into(),
            ));
        }
        goals::require_no_unfinished_goals(c, member.id)?;
    }
    steps.archive()?;
    input_queue::workspace::disarm(c, id)?;
    agents::cancel_descendants(c, id, DELETED_REASON, now)?;
    for run in dormant {
        commands::apply(
            c,
            &Command::SetRunState {
                lease: run.lease(),
                state: RunState::Cancelled,
                reason: Some(DELETED_REASON.into()),
            },
            now,
        )?;
        agents::turns::settle_cancelled(c, run.id, now)?;
    }
    let mut result = None;
    for member in members {
        // Cancelling a run can publish a finished shell result into the chat.
        let mut member = session(c, member.id)?;
        agents::turns::retire_timer(c, member.id)?;
        agents::wake_timers::remove_all(c, member.id)?;
        member.archived = true;
        member.metadata_revision = increment(member.metadata_revision)?;
        member.updated_at = member.updated_at.max(now);
        put_session(c, &member)?;
        emit(
            c,
            member.id,
            Event::SessionArchived {
                metadata_revision: member.metadata_revision,
            },
            now,
        )?;
        if member.id == id {
            result = Some(member);
        }
    }
    result
        .map(CommandResult::Session)
        .ok_or_else(|| StoreError::Corrupt("archived chat is missing from its family".into()))
}

pub(super) fn unarchive(
    c: &Connection,
    steps: schema::Steps<'_>,
    id: SessionId,
    expected: Revision,
    now: TimestampMs,
) -> Result<CommandResult> {
    let root = session(c, id)?;
    if !root.archived {
        return Err(StoreError::Conflict("This chat is not deleted.".into()));
    }
    if root.parent_id.is_some() {
        return Err(StoreError::Conflict(
            "This is a delegated agent chat. Restore its root chat instead.".into(),
        ));
    }
    commands::revision(root.metadata_revision, expected)?;
    steps.archive()?;
    let mut result = None;
    for mut member in family(c, id, true)? {
        member.archived = false;
        member.metadata_revision = increment(member.metadata_revision)?;
        member.updated_at = member.updated_at.max(now);
        put_session(c, &member)?;
        emit(
            c,
            member.id,
            Event::SessionUnarchived {
                metadata_revision: member.metadata_revision,
            },
            now,
        )?;
        if member.id == id {
            result = Some(member);
        }
    }
    result
        .map(CommandResult::Session)
        .ok_or_else(|| StoreError::Corrupt("restored chat is missing from its family".into()))
}
