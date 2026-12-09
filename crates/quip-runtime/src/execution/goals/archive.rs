//! Chat deletion cancels the family's unfinished goals in the same
//! transaction that archives the chat, so a deleted chat never keeps a goal
//! that the scheduler could wake.

use super::*;

/// Apply (or replay) an archive request against one journal.
pub(crate) fn archive_session(
    store: &mut Store,
    blobs: &BlobStore,
    request: &CommandRequest,
) -> StoreResult<CommandOutcome> {
    let Command::ArchiveSession { session_id, .. } = request.command else {
        return Err(StoreError::Invalid(
            "chat deletion requires an archive command".into(),
        ));
    };
    if let Some(outcome) = store.replay_command(request)? {
        return Ok(outcome);
    }
    let now = crate::now_ms();
    if !store.family_has_unfinished_goals(session_id)? {
        return store.execute(request, now);
    }
    let members: Vec<SessionId> = store
        .session_family(session_id)?
        .into_iter()
        .map(|session| session.id)
        .collect();
    store.execute_goal_operation(
        blobs,
        request.id,
        &("archive_session", request),
        now,
        |tx| {
            for member in members {
                cancel_goals(tx, blobs, member, now)?;
            }
            tx.execute_command(request)?;
            Ok(())
        },
    )?;
    store
        .replay_command(request)?
        .ok_or_else(|| StoreError::Corrupt("the chat deletion receipt was not recorded".into()))
}

fn cancel_goals(
    tx: &mut GoalTransaction<'_>,
    blobs: &BlobStore,
    session: SessionId,
    now: TimestampMs,
) -> StoreResult<()> {
    if let Some(record) = tx.active_goal(session)? {
        let mut goal = read_goal(blobs, &record)?;
        if goal.attempt().is_some() {
            return Err(StoreError::Busy(
                "This chat's goal turn is still finishing. Try again in a moment.".into(),
            ));
        }
        mutate(
            tx,
            blobs,
            &record,
            &mut goal,
            Authority::User,
            GoalCommand::Cancel,
            now,
        )?;
    }
    while let Some(record) = tx.next_queued_goal(session)? {
        let mut goal = read_goal(blobs, &record)?;
        mutate(
            tx,
            blobs,
            &record,
            &mut goal,
            Authority::User,
            GoalCommand::Cancel,
            now,
        )?;
    }
    Ok(())
}
