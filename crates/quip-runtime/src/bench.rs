//! Entry points for the workspace's performance harness (`quip-bench`).
//!
//! Hidden and unstable: nothing outside the workspace's benchmarks should use
//! it, and it changes with the daemon it mirrors.

use crate::{
    Result, RuntimeError,
    journal::{Job, JournalHandle, run_jobs},
};
use quip_agent::executor::Journal;
use quip_store::Store;
use std::{path::Path, sync::Arc, thread::JoinHandle};
use tokio::sync::mpsc;

/// Send one JSON string across a connected socket pair using the daemon's
/// frame writer and reader. Drive both ends together so a frame larger
/// than the socket buffer can make progress.
pub async fn transfer_frame(
    writer: &mut tokio::net::UnixStream,
    reader: &mut tokio::io::BufReader<tokio::net::UnixStream>,
    payload: &str,
) -> Result<String> {
    let ((), frame) = tokio::try_join!(
        crate::framing::write_frame(writer, &payload),
        crate::framing::read_frame(reader),
    )?;
    let frame = frame.ok_or_else(|| std::io::Error::from(std::io::ErrorKind::UnexpectedEof))?;
    Ok(serde_json::from_slice(&frame)?)
}

/// Prepare a synthetic goal using the fixture clock without starting a scheduler.
pub fn goal_command(
    store: &mut Store,
    blobs: &quip_store::BlobStore,
    request: &quip_types::GoalRequest,
    now: quip_types::TimestampMs,
) -> quip_store::Result<()> {
    crate::execution::goals::apply_at(store, blobs, request, false, now)?;
    Ok(())
}

/// The thread that owns a benchmark journal's store.
///
/// Dropping it leaves the thread to close the store on its own once the last
/// journal handle is gone.
#[derive(Debug)]
pub struct JournalThread(JoinHandle<()>);

impl JournalThread {
    /// Waits until the store has closed, which happens once every handle to
    /// the journal has been dropped. Joining while a handle is alive never
    /// returns.
    pub fn join(self) -> Result<()> {
        self.0.join().map_err(|_| RuntimeError::WorkerStopped)
    }
}

/// Opens the store at `database` on a dedicated thread, recovers interrupted
/// work, and returns the journal the executor would use, built as the daemon
/// builds it: the same bounded queue of 64 jobs to a thread named
/// `quip-journal` that runs each job against the store in turn and publishes
/// its commits to the journal's commit bus before the next.
pub fn journal(database: &Path) -> Result<(Arc<dyn Journal>, JournalThread)> {
    let (sender, mut receiver) = mpsc::channel::<Job>(64);
    let handle = JournalHandle::new(sender);
    let commits = handle.2.clone();
    let (ready, opened) = std::sync::mpsc::sync_channel(1);
    let database = database.to_path_buf();
    let worker = std::thread::Builder::new()
        .name("quip-journal".into())
        .spawn(move || {
            let store = Store::open(&database).and_then(|mut store| {
                store.recover_interrupted(crate::now_ms())?;
                Ok(store)
            });
            let mut store = match store {
                Ok(store) => {
                    commits.publish(&store);
                    let _ = ready.send(Ok(()));
                    store
                }
                Err(error) => {
                    let _ = ready.send(Err(error.to_string()));
                    return;
                }
            };
            run_jobs(&mut store, &mut receiver, &commits);
        })?;
    let failure = match opened.recv() {
        Ok(Ok(())) => return Ok((handle.shared(), JournalThread(worker))),
        Ok(Err(error)) => RuntimeError::State(error),
        Err(_) => RuntimeError::WorkerStopped,
    };
    let _ = worker.join();
    Err(failure)
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{BranchId, Command, CommandRequest, SessionId};

    #[tokio::test]
    async fn frame_benchmark_reuses_the_socket_at_the_wire_limit() {
        let (mut writer, peer) = tokio::net::UnixStream::pair().unwrap();
        let mut reader = tokio::io::BufReader::new(peer);
        let mut payload = "a".repeat(quip_types::MAX_FRAME_BYTES - 3);
        assert_eq!(
            transfer_frame(&mut writer, &mut reader, &payload)
                .await
                .unwrap(),
            payload
        );
        payload.push('b');
        assert!(matches!(
            transfer_frame(&mut writer, &mut reader, &payload).await,
            Err(RuntimeError::FrameTooLarge)
        ));
        assert_eq!(
            transfer_frame(&mut writer, &mut reader, "next")
                .await
                .unwrap(),
            "next"
        );
    }

    #[test]
    fn a_benchmark_journal_round_trips_through_its_own_thread() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("journal.sqlite3");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (journal, thread) = journal(&database).unwrap();
        let (session, branch) = (SessionId::new(), BranchId::new());
        let created = runtime
            .block_on(journal.execute_with_disposition(CommandRequest::new(
                Command::CreateSession {
                    id: session,
                    branch_id: branch,
                    parent_id: None,
                    cwd: directory.path().display().to_string(),
                    name: "Benchmark journal".into(),
                    environment: None,
                    tools: None,
                },
            )))
            .unwrap();
        assert_eq!(created.disposition, quip_store::CommandDisposition::Applied);
        let read = runtime.block_on(journal.get_session(session)).unwrap();
        assert_eq!(
            (read.id, read.name.as_str()),
            (session, "Benchmark journal")
        );
        assert_eq!(
            runtime.block_on(journal.get_branch(branch)).unwrap().id,
            branch
        );
        // The thread closes the store once the last handle is gone, so the
        // journal opens again with what the handle wrote.
        drop(journal);
        thread.join().unwrap();
        let store = Store::open(&database).unwrap();
        assert_eq!(store.get_session(session).unwrap().id, session);
    }

    #[test]
    fn a_store_that_cannot_open_is_reported_and_its_thread_ends() {
        let directory = tempfile::tempdir().unwrap();
        // A directory is not a database.
        let error = journal(directory.path()).err().unwrap();
        assert!(matches!(error, RuntimeError::State(_)), "{error}");
    }
}
