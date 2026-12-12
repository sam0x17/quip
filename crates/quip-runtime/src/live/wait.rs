//! `WaitEvents`, the session RPC's long-poll: one chat's journal events and
//! its run's preview, answered as soon as either has something new.
//!
//! A wait subscribes to the chat's commit watch and the run's preview watch
//! before it first reads, so nothing that lands after the read is missed.
//! It reads the journal on entry, after a commit to the chat, and for every
//! new snapshot except one that only grew the stream the client already
//! follows while it generates: that one is answered without a read.
//!
//! The answer comes with the delivery of the notices of the preview it
//! holds, for the caller to make once the answer is written. A preview read
//! but withheld, because the page did not reach the chat's head, delivers
//! nothing.

use super::{Delivery, LivePreviews};
use crate::{execution::store_error, journal::JournalHandle};
use quip_types::*;
use std::time::Duration;
use tokio::time::Instant;

/// How long a wait may last: what it asks for, up to [`MAX_EVENT_WAIT_MS`].
pub(crate) fn wait_limit(wait_ms: u32) -> Duration {
    Duration::from_millis(wait_ms.min(MAX_EVENT_WAIT_MS).into())
}

/// The fields of [`ClientAction::WaitEvents`].
pub(crate) struct WaitEvents {
    pub session_id: SessionId,
    pub after: EventSequence,
    pub limit: u32,
    pub preview: Option<PreviewWatch>,
    pub wait_ms: u32,
}

struct Page {
    events: Vec<JournalEvent>,
    head: EventSequence,
    session_head: EventSequence,
}

/// Answers a [`ClientAction::WaitEvents`] from `journal`, and from
/// `previews` when the daemon runs turns, with the delivery of the answered
/// preview's notices. The journal and previews are the connection's: an
/// ephemeral chat's own when it is bound.
pub(crate) async fn wait_events(
    journal: &JournalHandle,
    previews: Option<&LivePreviews>,
    request: WaitEvents,
) -> Result<(EventWait, Option<Delivery>), ProtocolError> {
    let WaitEvents {
        session_id,
        after,
        limit,
        preview,
        wait_ms,
    } = request;
    let deadline = Instant::now() + wait_limit(wait_ms);
    let watched = preview.as_ref().zip(previews);
    // Subscribe before the first read, so whatever lands after it wakes us.
    let mut commits = Some(journal.watch_commits(session_id));
    let mut snapshots = watched.map(|(watch, previews)| previews.watch(watch.run_id));
    let mut page = None;
    let mut committed = false;
    loop {
        // Snapshot before reading, so the read that follows holds whatever
        // the executor committed before it stored this snapshot.
        let snapshot = watched
            .and_then(|(watch, previews)| previews.fetch(watch.run_id, watch.after.as_ref()));
        let after_commits = snapshot
            .as_ref()
            .zip(watched)
            .is_some_and(|(snapshot, (watch, _))| !only_growth(&snapshot.preview, watch));
        if page.is_none() || committed || after_commits {
            page = Some(read(journal, session_id, after, limit).await?);
            #[cfg(test)]
            tests::after_read().await;
        }
        let read_events = &page.as_ref().expect("the journal was read above").events;
        let fresh = !read_events.is_empty() || snapshot.is_some();
        // With the journal's worker gone, the last read answers.
        if fresh || limit == 0 || commits.is_none() || Instant::now() >= deadline {
            let Page {
                events,
                head,
                session_head,
            } = page.take().expect("the journal was read above");
            // A preview may run ahead of events this page did not reach,
            // including all of them when it reads only the heads.
            let reached = events.last().map_or(after, |event| event.sequence);
            let drained = reached >= session_head;
            let (preview, delivery) = match snapshot.filter(|_| drained) {
                Some(fetched) => (Some(fetched.preview), fetched.delivery),
                None => (None, None),
            };
            let wait = EventWait {
                timed_out: !fresh && limit != 0 && commits.is_some(),
                events,
                head,
                session_head,
                preview,
            };
            return Ok((wait, delivery));
        }
        committed = false;
        tokio::select! {
            changed = commits.as_mut().expect("watching commits").changed() => {
                committed = true;
                if changed.is_err() {
                    commits = None;
                }
            }
            changed = async {
                snapshots.as_mut().expect("watching previews").changed().await
            }, if snapshots.is_some() => {
                if changed.is_err() {
                    snapshots = None;
                }
            }
            () = tokio::time::sleep_until(deadline) => {}
        }
    }
}

/// Whether `snapshot` only grew the stream the client follows while it
/// generates. Only the executor's `generation()` enters
/// [`TurnPhase::Generating`], and it always begins a new stream. The client
/// learned of the stream from an answer that held every commit before the
/// stream began. A generating snapshot holds only the stream's own output,
/// which comes before the stream's message, so it runs ahead of no commit,
/// even when a run that fails after committing that message publishes it
/// once more. The executor publishes every other phase in the stream it was
/// generating after commits: the stream's message and the tool's start, a
/// tool's result, compaction, the run's end.
fn only_growth(snapshot: &TurnPreview, watch: &PreviewWatch) -> bool {
    snapshot.phase == TurnPhase::Generating
        && watch
            .after
            .as_ref()
            .is_some_and(|after| after.stream_id == snapshot.stream_id)
}

/// The chat's events after `after` and both heads, in one journal job so no
/// commit falls between them.
async fn read(
    journal: &JournalHandle,
    session_id: SessionId,
    after: EventSequence,
    limit: u32,
) -> Result<Page, ProtocolError> {
    journal
        .call(move |store| {
            let events = if limit == 0 {
                Vec::new()
            } else {
                store.read_session_events(session_id, after, limit)?
            };
            Ok(Page {
                events,
                head: store.last_event_sequence()?,
                session_head: store.session_head(session_id)?,
            })
        })
        .await
        .map_err(store_error)
}

#[cfg(test)]
#[path = "wait_tests.rs"]
mod tests;
