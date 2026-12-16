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
        retry_at: Instant,
        backoff: Duration,
    },
}

impl Recovery {
    pub(super) fn choose(previous: Option<&Self>, fallback: bool, now: Instant) -> Self {
        let backoff = match previous {
            Some(last @ Self::Single { retry_at, .. }) if !fallback && now < *retry_at => {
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
                retry_at: now + backoff,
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
    pub(super) fn signal(&self) -> Option<&Arc<AtomicBool>> {
        match self {
            Self::Parallel { failed, .. } => Some(failed),
            _ => None,
        }
    }
}
