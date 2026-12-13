//! The engine transitions and the order they run in (design section 7.9).
//!
//! Lifecycle stops and restarts, engine commands, capacity probes and
//! inventory swaps all stop or reconfigure the managed engine. The server
//! runs one at a time and owns the engine controller while it does, and a
//! route request waits on the routes' transition lock meanwhile, so the
//! lock keeps its role. This module decides which waiting transition starts
//! once the engine is free.
//!
//! The priorities, highest first:
//!
//! 1. A lifecycle stop or restart of the daemon, which is also how saved
//!    settings that wait for a restart are applied, and `quip engine stop`,
//!    `start` or `restart`. A lifecycle stop or restart, `quip engine stop`
//!    and the daemon's shutdown end a running probe or inventory swap
//!    early ([`preempt`]); nothing else is preempted, and every other
//!    arrival is refused as busy while a transition runs.
//! 2. An inventory swap, which relaunches the engine to serve models
//!    installed since it started. It waits for a drain point and coalesces:
//!    one swap adds every model installed by then. Ended early while it
//!    waits for the requests in flight, it changes nothing and stays
//!    pending; ended once it stopped the engine, it launches nothing.
//! 3. A capacity probe. An automatic one waits while a swap is pending. An
//!    explicit one runs, and the production engine it starts again serves
//!    every installed model, so it takes the pending swap's place.

use super::{EngineRoutes, ProbeHandle, ProbeStop, SwapCheck};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::watch,
    time::{Instant, Interval, MissedTickBehavior},
};

/// How often a pending swap looks for its drain point.
const SWAP_POLL: Duration = Duration::from_millis(250);

/// How long after reading the installed models a turn whose saved default
/// model is not listed has them read again.
const UNLISTED_DEFAULT_REREAD: Duration = Duration::from_secs(10);

/// An engine transition that waits for the engine to be free, ordered
/// from the highest priority. Lifecycle commands, engine commands and
/// probes a client asks for arrive instead: one that arrives while another
/// transition runs is refused as busy, and its client asks again, except
/// that a lifecycle stop and `quip engine stop` cancel a running probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Transition {
    /// `quip engine stop`, held while a probe ended.
    EngineStop,
    /// Production starting again after a probe left it stopped for a
    /// daemon stop that did not happen.
    EngineStart,
    /// A swap to a generation that serves newly installed models.
    Inventory,
    /// The probe the daemon starts by itself once it has been idle.
    AutomaticProbe,
}

/// What waits for the engine while no transition runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Waiting {
    /// A `quip engine stop` held while a probe ended.
    pub held_stop: bool,
    /// Production is to start again after a probe left it stopped for a
    /// daemon stop that did not happen.
    pub relaunch: bool,
    /// Models were installed since the generation started: the swap waits
    /// for its drain point until `swap_due` says it may start.
    pub swap_pending: bool,
    pub swap_due: bool,
    /// The idle window of the automatic probe has passed.
    pub automatic_probe: bool,
}

/// Which waiting transition starts once the engine is free, by priority.
/// An automatic probe waits while a swap is pending, even one that is not
/// due yet, so it never measures the generation about to be replaced.
pub(crate) fn next(waiting: Waiting) -> Option<Transition> {
    if waiting.held_stop {
        Some(Transition::EngineStop)
    } else if waiting.relaunch {
        Some(Transition::EngineStart)
    } else if waiting.swap_pending && waiting.swap_due {
        Some(Transition::Inventory)
    } else if waiting.automatic_probe && !waiting.swap_pending {
        Some(Transition::AutomaticProbe)
    } else {
        None
    }
}

/// Ask the running capacity probe or inventory swap to end early for a
/// lifecycle stop or restart, `quip engine stop` or the daemon's shutdown,
/// which come first (priority 1). A probe ends as `stop` says. Returns
/// what a client is told if it has not ended in time, or `None` when
/// neither runs.
pub(crate) fn preempt(
    probe: Option<&ProbeHandle>,
    routes: Option<&EngineRoutes>,
    stop: ProbeStop,
) -> Option<&'static str> {
    if let Some(handle) = probe {
        handle.stop(stop);
        return Some("the capacity probe has not stopped yet; retry");
    }
    routes.is_some_and(EngineRoutes::stop_swap).then_some(
        "the engine has not finished starting the models installed since it launched; retry",
    )
}

/// Follows what changes the models a running engine is to serve: an
/// install the daemon finished, and a turn whose saved default model is
/// not listed; and while a swap waits, its drain point.
pub(crate) struct InventoryWatch {
    installs: watch::Receiver<u64>,
    routes: Option<Arc<EngineRoutes>>,
    /// The installed models are to be read again.
    stale: bool,
    read_at: Option<Instant>,
    poll: Interval,
}

impl InventoryWatch {
    pub(crate) fn new(installs: watch::Receiver<u64>, routes: Option<Arc<EngineRoutes>>) -> Self {
        let mut poll = tokio::time::interval(SWAP_POLL);
        poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Self {
            installs,
            routes,
            stale: false,
            read_at: None,
            poll,
        }
    }

    /// Whether the installed models are to be read now; the caller reads
    /// them.
    pub(crate) fn take_stale(&mut self) -> bool {
        if self.stale {
            self.stale = false;
            self.read_at = Some(Instant::now());
            return true;
        }
        false
    }

    /// Where a swap to the added models stands.
    pub(crate) fn swap_check(&self) -> SwapCheck {
        self.routes
            .as_ref()
            .map_or(SwapCheck::None, |routes| routes.swap_check())
    }

    /// Resolves when the installed models are to be read again, or a
    /// pending swap may have reached its drain point. Cancel-safe.
    pub(crate) async fn changed(&mut self) {
        let Some(routes) = self.routes.clone() else {
            return std::future::pending().await;
        };
        let pending = routes.swap_check() != SwapCheck::None;
        tokio::select! {
            Ok(()) = self.installs.changed() => self.stale = true,
            () = routes.wanted() => {
                if routes.take_unlisted_default()
                    && self
                        .read_at
                        .is_none_or(|at| at.elapsed() >= UNLISTED_DEFAULT_REREAD)
                {
                    self.stale = true;
                }
            }
            _ = self.poll.tick(), if pending => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Transition; 4] = [
        Transition::EngineStop,
        Transition::EngineStart,
        Transition::Inventory,
        Transition::AutomaticProbe,
    ];

    #[test]
    fn transitions_are_ordered_by_priority() {
        let mut sorted = ALL;
        sorted.sort();
        assert_eq!(sorted, ALL);
    }

    /// Each pair of waiting transitions starts the higher one first; an
    /// automatic probe waits for any pending swap, and a swap waits for its
    /// drain point.
    #[test]
    fn the_highest_waiting_transition_starts_first() {
        let all = Waiting {
            held_stop: true,
            relaunch: true,
            swap_pending: true,
            swap_due: true,
            automatic_probe: true,
        };
        assert_eq!(next(all), Some(Transition::EngineStop));
        let without_stop = Waiting {
            held_stop: false,
            ..all
        };
        assert_eq!(next(without_stop), Some(Transition::EngineStart));
        let swap = Waiting {
            relaunch: false,
            ..without_stop
        };
        assert_eq!(next(swap), Some(Transition::Inventory));
        // A swap waiting for its drain point lets nothing lower start.
        let draining = Waiting {
            swap_due: false,
            ..swap
        };
        assert_eq!(next(draining), None);
        let idle = Waiting {
            swap_pending: false,
            ..draining
        };
        assert_eq!(next(idle), Some(Transition::AutomaticProbe));
        assert_eq!(next(Waiting::default()), None);
        // A due flag without a pending swap starts nothing.
        assert_eq!(
            next(Waiting {
                swap_due: true,
                ..Waiting::default()
            }),
            None
        );
    }
}
