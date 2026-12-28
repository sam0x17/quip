//! One connection's remote footer. Poll only the bound chat, never in the
//! journal worker. Slow storage can delay a label without delaying the chat.

use crate::checkout::Sample;
use quip_types::SessionId;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Watch {
    scope: Option<(SessionId, String)>,
    pending: Option<tokio::task::JoinHandle<Sample>>,
    last_read: Option<Instant>,
    sample: Sample,
}

impl Watch {
    pub(super) async fn poll(&mut self, id: SessionId, cwd: &str) -> Option<String> {
        if !matches!(&self.scope, Some((chat, dir)) if *chat == id && dir == cwd) {
            // Discard any late read of a previous checkout, even after a
            // move back to the original directory.
            *self = Self {
                scope: Some((id, cwd.to_owned())),
                ..Self::default()
            };
        }
        if self.pending.is_none()
            && self
                .last_read
                .is_none_or(|at| at.elapsed() >= Duration::from_millis(200))
        {
            self.last_read = Some(Instant::now());
            let last = self.sample.clone();
            let dir = PathBuf::from(cwd);
            self.pending = Some(tokio::task::spawn_blocking(move || {
                let next = last.sample(&dir);
                if next.confirmed_by(&last) {
                    return next;
                }
                // Confirm a change within one metadata poll, avoiding
                // intermediate labels when a ref is briefly empty.
                std::thread::sleep(Duration::from_millis(4));
                let check = next.sample(&dir);
                if check.confirmed_by(&next) {
                    check
                } else {
                    last
                }
            }));
        }
        // The normal response includes this poll's sample. On a slow read
        // keep at most one task and pick up its result at a later poll.
        if let Some(task) = &mut self.pending
            && let Ok(result) = tokio::time::timeout(Duration::from_millis(12), task).await
        {
            self.pending = None;
            if let Ok(sample) = result {
                self.sample = sample;
            }
        }
        self.sample.label().map(str::to_owned)
    }
}
