//! Opening the link a fullscreen click chose, with the system's opener.

use super::{Update, Worker};
use crate::links::{OPENER, open_target};
use tokio::sync::mpsc;

impl Worker {
    /// Open `target` with the system's opener in a task of its own, so an opener that takes
    /// its time never holds the worker. A failure comes back as [`Update::LinkFailed`].
    pub(super) fn open_link(&self, target: String) {
        spawn_open(OPENER, target, self.updates.clone());
    }
}

/// Open `target` with `program`, and report a failure on `updates`.
fn spawn_open(program: &'static str, target: String, updates: mpsc::Sender<Update>) {
    tokio::spawn(async move {
        if let Err(error) = open_target(program, &target).await {
            let _ = updates.send(Update::LinkFailed(error)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_failed_open_reaches_the_client() {
        let (updates, mut received) = mpsc::channel(1);
        spawn_open("false", "https://e.example".into(), updates.clone());
        assert!(matches!(
            received.recv().await,
            Some(Update::LinkFailed(error)) if error == "false exited with status 1"
        ));
        // An open that succeeds reports nothing.
        spawn_open("true", "https://e.example".into(), updates);
        assert!(received.recv().await.is_none());
    }
}
