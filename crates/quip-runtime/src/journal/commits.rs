//! Per-chat commit watches over one journal.
//!
//! A journal's worker runs one job at a time. After each job it reads the
//! journal's newest committed event, a single lookup of the last row. When
//! that advanced past the newest it read after the previous job and someone
//! watches, it asks the store which chats the new events belong to. Only
//! committed rows are read, so a transaction that rolled back wakes nobody,
//! and the commit that later reuses its sequence wakes the chat it touched.

use super::Job;
use quip_store::Store;
use quip_types::{EventSequence, SessionId};
use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard, PoisonError},
};
use tokio::sync::{mpsc, watch};

type Heads = Vec<(SessionId, EventSequence)>;

/// Wakes in-process waiters when a job commits events for the chat they watch.
#[derive(Default)]
pub(crate) struct CommitBus(Mutex<Commits>);

#[derive(Default)]
struct Commits {
    /// The journal's newest committed event after the last job, or `None`
    /// before the worker first read it.
    seen: Option<EventSequence>,
    /// Created by the first watcher of a chat; dropped once no receiver
    /// remains.
    watches: HashMap<SessionId, watch::Sender<EventSequence>>,
    closed: bool,
}

impl CommitBus {
    /// A receiver that changes when a job that ends after this call commits
    /// an event for the chat. A job ends once the worker has published its
    /// commits, which it does after the job has replied, so a job that
    /// replied before this call may still change the receiver. A receiver
    /// may also change with nothing new for its chat, when the worker could
    /// not tell chats apart. Once the journal's worker stops, `changed`
    /// fails.
    ///
    /// The value is only a wake signal, never the chat's head. It starts at 0
    /// and grows to the newest sequence published since the chat's watch was
    /// made, but the bus drops a chat's watch once its last receiver goes, so
    /// the next watcher starts at 0 again however far the chat has got. Read
    /// the journal after subscribing to learn where the chat is.
    pub(crate) fn watch(&self, session: SessionId) -> watch::Receiver<EventSequence> {
        let mut commits = self.lock();
        if commits.closed {
            return watch::channel(0).1;
        }
        commits
            .watches
            .entry(session)
            .or_insert_with(|| watch::channel(0).0)
            .subscribe()
    }

    /// Publishes what the job that just finished committed. Only the
    /// journal's worker calls this: once before the journal is announced,
    /// then after every job.
    pub(crate) fn publish(&self, store: &Store) {
        self.publish_with(
            || store.last_event_sequence(),
            |after| store.session_heads_since(after),
        );
    }

    fn publish_with(
        &self,
        last: impl FnOnce() -> quip_store::Result<EventSequence>,
        heads_since: impl FnOnce(EventSequence) -> quip_store::Result<Heads>,
    ) {
        let (watched, seen) = {
            let mut commits = self.lock();
            commits
                .watches
                .retain(|_, watch| watch.receiver_count() != 0);
            (!commits.watches.is_empty(), commits.seen)
        };
        // Read outside the lock, so subscribing never waits on SQLite. Only
        // this worker changes `seen`.
        let read = last().and_then(|last| match seen {
            Some(seen) if watched && last > seen => Ok((last, Some(heads_since(seen)?))),
            Some(_) => Ok((last, Some(Vec::new()))),
            // With no earlier read, no chat can be told apart.
            None => Ok((last, None)),
        });
        let mut commits = self.lock();
        let heads = match read {
            Ok((last, heads)) => {
                commits.seen = Some(seen.map_or(last, |seen| seen.max(last)));
                heads
            }
            // Compare from the last good read after the next job.
            Err(_) => None,
        };
        match heads {
            Some(heads) => {
                for (session, head) in heads {
                    if let Some(watch) = commits.watches.get(&session) {
                        watch.send_if_modified(|value| {
                            let newer = head > *value;
                            *value = (*value).max(head);
                            newer
                        });
                    }
                }
            }
            // Wake every watcher to read the journal for itself.
            None => {
                for watch in commits.watches.values() {
                    watch.send_modify(|_| {});
                }
            }
        }
    }

    /// Ends every wait. Later watchers see a closed receiver at once.
    pub(crate) fn close(&self) {
        let mut commits = self.lock();
        commits.closed = true;
        commits.seen = None;
        commits.watches.clear();
    }

    fn lock(&self) -> MutexGuard<'_, Commits> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A journal worker's loop: runs each job in order until every handle is
/// gone, publishing each job's commits before the next job starts, then
/// closes the bus. A job that panics stops the worker and closes the bus as
/// it unwinds. Publish once before handing out the first handle, so the bus
/// knows where the journal ends before anyone can watch it.
pub(crate) fn run_jobs(store: &mut Store, jobs: &mut mpsc::Receiver<Job>, commits: &CommitBus) {
    let _close = CloseOnDrop(commits);
    while let Some(job) = jobs.blocking_recv() {
        job(store);
        commits.publish(store);
    }
}

/// Closes the bus however the worker's loop ends, so that live handles do
/// not leave a stopped worker's watchers waiting.
struct CloseOnDrop<'a>(&'a CommitBus);

impl Drop for CloseOnDrop<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[cfg(test)]
#[path = "commits_tests.rs"]
mod tests;
