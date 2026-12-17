//! Failure belongs to one launch. Stale observations from its router
//! cannot degrade a subsequent healthy worker.
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::time::Instant;

#[derive(Debug, Clone)]
pub(super) enum Recovery {
    Parallel {
        failed: Arc<AtomicBool>,
        backoff: Duration,
        since: Instant,
    },
    Single {
        // A newly chosen worker has no deadline until publication.
        retry_at: Option<Instant>,
        backoff: Duration,
    },
}

impl Recovery {
    pub(super) fn choose(previous: Option<&Self>, fallback: bool, now: Instant) -> Self {
        let backoff = match previous {
            Some(last @ Self::Single { retry_at, .. })
                if !fallback && retry_at.is_none_or(|at| now < at) =>
            {
                return last.clone();
            }
            Some(Self::Single { backoff, .. }) => *backoff,
            Some(Self::Parallel { backoff, since, .. })
                if now.saturating_duration_since(*since) < Duration::from_secs(300) =>
            {
                *backoff
            }
            _ => Duration::ZERO,
        };
        if fallback
            || matches!(previous,Some(Self::Parallel{failed,..}) if failed.load(Ordering::Acquire))
        {
            let backoff = (backoff * 2).clamp(Duration::from_secs(30), Duration::from_secs(300));
            Self::Single {
                retry_at: None,
                backoff,
            }
        } else {
            Self::Parallel {
                failed: Arc::default(),
                backoff,
                since: now,
            }
        }
    }
    pub(super) fn published(&mut self, now: Instant) {
        match self {
            Self::Parallel { since, .. } => *since = now,
            Self::Single { retry_at, backoff } => {
                // An unrelated refresh can carry a running cooldown.
                retry_at.get_or_insert(now + *backoff);
            }
        }
    }

    pub(super) fn signal(&self) -> Option<&Arc<AtomicBool>> {
        match self {
            Self::Parallel { failed, .. } => Some(failed),
            _ => None,
        }
    }
}
