//! Let an automatic updater observe the gap between runs. The journal
//! already contains the next goal or agent work. Leave it unclaimed
//! briefly, without closing admission or interrupting a running turn.

use super::{Lifecycle, RuntimePaths, Supervisor};
use crate::update_queue::UpdateQueue;
use quip_types::CommandId;
use std::time::Duration;
use tokio::time::Instant;

// The automatic installer polls every five seconds. Allow time for one
// poll and its preparation, even if the installer just missed the gap.
const OPPORTUNITY: Duration = Duration::from_secs(7);
const RECHECK: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(super) struct UpdateHandoff {
    owned: bool,
    waiting: Option<Window>,
}

struct Window {
    approval: (CommandId, String),
    until: Instant,
    next: Instant,
}

impl UpdateHandoff {
    /// Return the next wake only while automatic scheduling should wait.
    /// Check the filesystem once per boundary and at most four times a
    /// second inside a window, regardless of client activity.
    pub(super) fn check(
        &mut self,
        paths: &RuntimePaths,
        lifecycle: &Lifecycle,
        supervisor: Option<&Supervisor>,
        engine_changing: bool,
    ) -> Option<Instant> {
        let owned = supervisor.is_some_and(Supervisor::blocks_update);
        let finished = std::mem::replace(&mut self.owned, owned) && !owned;
        if !finished && self.waiting.is_none() {
            return None;
        }
        if !lifecycle.admission.is_open() || lifecycle.blocks_update(owned, engine_changing) {
            self.release(supervisor);
            return None;
        }
        let now = Instant::now();
        if finished {
            self.waiting = Some(Window {
                approval: UpdateQueue::waiting_approval(paths)?,
                until: now + OPPORTUNITY,
                next: now + RECHECK,
            });
        }
        let window = self.waiting.as_mut()?;
        if now < window.until {
            if now < window.next {
                return Some(window.next);
            }
            if UpdateQueue::waiting_approval(paths).as_ref() == Some(&window.approval) {
                window.next = (now + RECHECK).min(window.until);
                return Some(window.next);
            }
        }
        self.release(supervisor);
        None
    }

    pub(super) fn release(&mut self, supervisor: Option<&Supervisor>) {
        if self.waiting.take().is_some()
            && let Some(supervisor) = supervisor
        {
            // Goals keep their deadline. Agents may have only a notification.
            supervisor.notify_agent_scheduler();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::DaemonIdentity;
    use std::{fs::DirBuilder, os::unix::fs::DirBuilderExt};

    #[test]
    fn only_one_bounded_opportunity_per_boundary_for_a_live_matching_waiter() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let other = RuntimePaths::new(root.path().join("other"), &paths.config).unwrap();
        for path in [&paths.state, &paths.config, &other.state] {
            DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        let config = paths.config.canonicalize().unwrap();
        let lifecycle = Lifecycle::new(DaemonIdentity {
            instance_id: CommandId::new(),
            pid: std::process::id(),
            state_dir: paths.state.clone(),
            config_dir: config.clone(),
            executable: std::env::current_exe().unwrap(),
            service_id: None,
        });
        let queue = UpdateQueue::open(&paths).unwrap().unwrap();
        let waiter = queue.announce_wait().unwrap();
        assert!(UpdateQueue::waiting_approval(&paths).is_none());
        let stage = |digest: &str| Ok(config.join("service/bin").join(digest).join("quip"));
        let candidate = queue.stage(None, &"a".repeat(64), stage).unwrap();
        assert!(UpdateQueue::waiting_approval(&other).is_none());
        assert!(UpdateQueue::waiting_approval(&paths).is_some());

        let check = |gap: &mut UpdateHandoff| gap.check(&paths, &lifecycle, None, false);
        let mut gap = UpdateHandoff::default();
        assert!(check(&mut gap).is_none(), "no work has finished");
        gap.owned = true;
        assert!(check(&mut gap).is_some());
        let window = gap.waiting.as_mut().unwrap();
        window.next = Instant::now();
        let end = window.until;
        assert!(check(&mut gap).is_some());
        assert_eq!(gap.waiting.as_ref().unwrap().until, end);
        gap.waiting.as_mut().unwrap().until = Instant::now();
        assert!(check(&mut gap).is_none());
        assert!(check(&mut gap).is_none(), "a timeout cannot renew the hold");

        gap.owned = true;
        assert!(check(&mut gap).is_some());
        queue
            .stage_explicit(
                Some(candidate.id),
                &candidate.sha256,
                &config.join("quip"),
                stage,
            )
            .unwrap();
        gap.waiting.as_mut().unwrap().next = Instant::now();
        assert!(check(&mut gap).is_none(), "the approval changed");
        gap.owned = true;
        assert!(check(&mut gap).is_some());
        let permit = lifecycle.admission.enter().unwrap();
        assert!(check(&mut gap).is_none(), "new work takes priority");
        drop(permit);
        assert!(check(&mut gap).is_none());
        drop(waiter);
        gap.owned = true;
        assert!(
            check(&mut gap).is_none(),
            "a queued file alone cannot delay work"
        );
    }
}
