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

use super::parallel::Growth;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Retry {
    MoreSlots,
    MoreCache { target: Growth, ready: bool },
}

#[derive(Debug, Clone)]
pub(super) enum Recovery {
    Parallel {
        failed: Arc<AtomicBool>,
        backoff: Duration,
        since: Instant,
        retry: Option<Retry>,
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
            Some(Self::Parallel {
                backoff,
                since,
                retry,
                ..
            }) if retry.is_some()
                || now.saturating_duration_since(*since) < Duration::from_secs(300) =>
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
                retry: None,
            }
        }
    }
    pub(super) fn retry_at(&self) -> Option<Instant> {
        match self {
            Self::Single { retry_at, .. } => *retry_at,
            Self::Parallel {
                retry: Some(Retry::MoreSlots | Retry::MoreCache { ready: true, .. }),
                since,
                backoff,
                ..
            } => Some(*since + *backoff),
            Self::Parallel { .. } => None,
        }
    }

    /// Retry smaller pools too. No active answer is interrupted to grow one.
    pub(super) fn constrained(mut self, reason: Retry) -> Self {
        if let Self::Parallel { retry, backoff, .. } = &mut self {
            *retry = Some(reason);
            *backoff = (*backoff * 2).clamp(Duration::from_secs(30), Duration::from_secs(300));
        }
        self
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

#[test]
fn cooldown_tracks_published_service_across_repeated_failures() {
    let mut now = Instant::now();
    let mut parallel = Recovery::choose(None, false, now);
    for seconds in [30, 60, 120, 240, 300, 300] {
        let failed = parallel.signal().unwrap();
        failed.store(true, Ordering::Release);
        let mut solo = Recovery::choose(Some(&parallel), false, now);
        assert!(matches!(solo, Recovery::Single { retry_at: None, .. }));

        // A slow cold start must consume none of the service interval.
        now += Duration::from_secs(310);
        solo.published(now);
        let due = now + Duration::from_secs(seconds);
        let refresh = due - Duration::from_millis(1);
        let mut solo = Recovery::choose(Some(&solo), false, refresh);
        solo.published(refresh);
        assert!(matches!(solo, Recovery::Single { retry_at: Some(at), .. } if at == due));

        let mut next = Recovery::choose(Some(&solo), false, due);
        assert!(!next.signal().unwrap().load(Ordering::Acquire));
        // The stability interval also starts when the worker is published.
        now = due + Duration::from_secs(310);
        next.published(now);
        parallel = next;
    }
    now += Duration::from_secs(300);
    parallel.signal().unwrap().store(true, Ordering::Release);
    let mut solo = Recovery::choose(Some(&parallel), false, now);
    solo.published(now);
    assert!(
        matches!(solo, Recovery::Single { retry_at: Some(at), .. } if at == now + Duration::from_secs(30))
    );
}

#[test]
fn transient_memory_pressure_does_not_pin_a_smaller_pool() {
    let now = Instant::now();
    let mut one = Recovery::choose(None, true, now);
    one.published(now);
    let next = one.retry_at().unwrap();
    let mut reduced = Recovery::choose(Some(&one), false, next).constrained(Retry::MoreSlots);
    assert!(reduced.signal().is_some());
    reduced.published(next);
    let retry = reduced.retry_at().unwrap();
    assert_eq!(retry - next, Duration::from_secs(60));
    let normal = Recovery::choose(Some(&reduced), false, retry);
    assert!(normal.signal().is_some());
    assert_eq!(normal.retry_at(), None);
}
