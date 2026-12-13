//! Clipboard writes, one at a time in the order they were asked for.
//!
//! A clipboard tool can take up to its five-second timeout. Copies therefore run in a task of
//! their own, so a fullscreen selection's copy never holds the worker. One task takes every copy
//! in turn, since two that ran side by side could finish in either order and leave the older
//! text on the clipboard. The upstream darwin copies land in order too: each goes through the native
//! clipboard first.

use super::{Update, Worker};
use crate::terminal::Delivery;
use std::{io, sync::OnceLock};
use tokio::sync::{mpsc, oneshot};

/// The copy task's queue, started by the first copy.
#[derive(Default)]
pub(super) struct Queue(OnceLock<mpsc::UnboundedSender<Job>>);

/// Text waiting for the clipboard, and who hears how the write went.
struct Job {
    text: String,
    reply: Reply,
}

enum Reply {
    /// A fullscreen selection: the task reports [`Update::Copied`] to the client.
    Client,
    /// Chat text: the worker waits for the result and reports it itself.
    Worker(oneshot::Sender<io::Result<()>>),
}

impl Queue {
    /// Start the copy task, which writes each job's text with `write`.
    fn start<W, F>(updates: mpsc::Sender<Update>, write: W) -> mpsc::UnboundedSender<Job>
    where
        W: Fn(String) -> F + Send + 'static,
        F: Future<Output = io::Result<Delivery>> + Send + 'static,
    {
        let (jobs, mut queue) = mpsc::unbounded_channel::<Job>();
        tokio::spawn(async move {
            while let Some(Job { text, reply }) = queue.recv().await {
                let result = write(text).await;
                match reply {
                    Reply::Client => {
                        let result = result.map_err(|error| error.to_string());
                        if updates.send(Update::Copied(result)).await.is_err() {
                            break;
                        }
                    }
                    Reply::Worker(done) => {
                        let _ = done.send(result.map(|_| ()));
                    }
                }
            }
        });
        jobs
    }

    /// A queue whose task writes with `write` instead of the clipboard tools.
    #[cfg(test)]
    pub(super) fn with_writer<W, F>(updates: mpsc::Sender<Update>, write: W) -> Self
    where
        W: Fn(String) -> F + Send + 'static,
        F: Future<Output = io::Result<()>> + Send + 'static,
    {
        let write = move |text| {
            let written = write(text);
            async move { written.await.map(|()| Delivery::Clipboard) }
        };
        Self(OnceLock::from(Self::start(updates, write)))
    }
}

/// The copy task's write: the clipboard tools `/copy` uses, or OSC 52.
async fn write(text: String) -> io::Result<Delivery> {
    crate::terminal::copy_to_clipboard(&text).await
}

fn stopped() -> io::Error {
    io::Error::other("the clipboard task stopped")
}

impl Worker {
    fn clipboard_jobs(&self) -> &mpsc::UnboundedSender<Job> {
        self.clipboard
            .0
            .get_or_init(|| Queue::start(self.updates.clone(), write))
    }

    /// Copy a fullscreen selection after the copies already queued. The client hears the
    /// result as [`Update::Copied`], while the worker moves on at once.
    pub(super) async fn copy_selection(&self, text: String) {
        let job = Job {
            text,
            reply: Reply::Client,
        };
        if self.clipboard_jobs().send(job).is_err() {
            self.emit(Update::Copied(Err(stopped().to_string()))).await;
        }
    }

    /// Copy chat text after the copies already queued, and wait for the clipboard.
    async fn write_clipboard(&self, text: String) -> io::Result<()> {
        let (done, result) = oneshot::channel();
        let job = Job {
            text,
            reply: Reply::Worker(done),
        };
        self.clipboard_jobs().send(job).map_err(|_| stopped())?;
        result.await.unwrap_or_else(|_| Err(stopped()))
    }

    /// Copy `text` and report it with [`Update::Clipboard`]: `copied` when it reached the
    /// clipboard, or `empty` when there was none.
    pub(super) async fn copy_text(&self, text: Option<String>, copied: &str, empty: &str) {
        let (message, copied) = match text {
            Some(text) => match self.write_clipboard(text).await {
                Ok(()) => (copied.to_owned(), true),
                Err(error) => (format!("Clipboard write failed: {error}"), false),
            },
            None => (empty.to_owned(), false),
        };
        self.emit(Update::Clipboard { message, copied }).await;
    }
}
