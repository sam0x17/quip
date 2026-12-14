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
//! 2. A model removal, sent as an engine control. It excludes new routes
//!    through the transition lock and drops a pending addition of its model.
//! 3. An inventory swap, which relaunches the engine to serve models
//!    installed since it started. It waits for a drain point and coalesces:
//!    one swap adds every model installed by then. Ended early while it
//!    waits for the requests in flight, it changes nothing and stays
//!    pending; ended once it stopped the engine, it launches nothing.
//! 4. A capacity probe. An automatic one waits while a swap is pending. An
//!    explicit one runs, and the production engine it starts again serves
//!    every installed model, so it takes the pending swap's place.

use super::{EngineController, EngineRoutes, ProbeHandle, ProbeStop, SwapCheck};
use crate::RuntimePaths;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::watch,
    time::{Instant, Interval, MissedTickBehavior},
};

/// How often a pending swap looks for its drain point.
const SWAP_POLL: Duration = Duration::from_millis(250);

/// How long after reading the installed models a listing of the chat
/// models, or a turn whose saved default model is not listed, has them
/// read again.
const REREAD_INTERVAL: Duration = Duration::from_secs(10);

/// An engine transition that waits for the engine to be free, ordered
/// from the highest priority. Lifecycle commands, engine commands and
/// probes a client asks for arrive instead: one that arrives while another
/// transition runs is refused as busy, and its client asks again, except
/// that a lifecycle stop and `quip engine stop` end a running probe or
/// inventory swap ([`preempt`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Transition {
    /// `quip engine stop`, held while a probe or an inventory swap ended.
    EngineStop,
    /// Production starting again after a probe or an inventory swap left
    /// it stopped for a daemon stop that did not happen.
    EngineStart,
    /// A swap to a generation that serves newly installed models.
    Inventory,
    /// The probe the daemon starts by itself once it has been idle.
    AutomaticProbe,
}

/// What waits for the engine while no transition runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Waiting {
    /// A `quip engine stop` held while a probe or an inventory swap ended.
    pub held_stop: bool,
    /// Production is to start again after a probe or an inventory swap
    /// left it stopped for a daemon stop that did not happen.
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
/// install the daemon finished, at once, and a listing of the chat models
/// or a turn whose saved default model is not listed, at most once every
/// [`REREAD_INTERVAL`]; and while a swap waits, its drain point.
pub(crate) struct InventoryWatch {
    installs: watch::Receiver<u64>,
    routes: Option<Arc<EngineRoutes>>,
    /// The installed models are to be read again now.
    stale: bool,
    /// They are to be read again once the interval since the last read
    /// has passed.
    requested: bool,
    read_at: Option<Instant>,
    /// [`REREAD_INTERVAL`], or a test's.
    interval: Duration,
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
            requested: false,
            read_at: None,
            interval: REREAD_INTERVAL,
            poll,
        }
    }

    /// Whether the installed models are to be read now; the caller reads
    /// them.
    pub(crate) fn take_stale(&mut self) -> bool {
        let due =
            self.stale || self.requested && self.reread_at().is_none_or(|at| at <= Instant::now());
        if due {
            self.stale = false;
            self.requested = false;
            self.read_at = Some(Instant::now());
        }
        due
    }

    /// When a requested read may run: the interval after the last read.
    fn reread_at(&self) -> Option<Instant> {
        self.read_at.map(|at| at + self.interval)
    }

    /// What waits for the engine now. `engine` is the controller, `None`
    /// while a transition holds it, when nothing else starts; `held_stop`
    /// says a `quip engine stop` was held for a probe, and `open` that the
    /// daemon admits work. The installed models are read first when they
    /// are to be read and the controller is here; while a probe holds it,
    /// they stay to be read until it hands it back.
    pub(crate) async fn waiting(
        &mut self,
        engine: Option<&EngineController>,
        paths: &RuntimePaths,
        held_stop: bool,
        open: bool,
    ) -> Waiting {
        let Some(controller) = engine else {
            return Waiting {
                swap_pending: self.swap_check() != SwapCheck::None,
                ..Waiting::default()
            };
        };
        if self.take_stale() {
            controller.refresh_inventory(paths).await;
        }
        controller.observe_gpu_wait();
        let swap = self.swap_check();
        Waiting {
            held_stop,
            relaunch: open && controller.needs_relaunch(),
            swap_pending: swap != SwapCheck::None
                || self
                    .routes
                    .as_ref()
                    .is_some_and(|routes| routes.suppress_auto_probe()),
            swap_due: open && swap == SwapCheck::Due,
            automatic_probe: false,
        }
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
        // A read asked for within the interval runs once it has passed.
        let reread_at = self.reread_at().filter(|_| self.requested);
        tokio::select! {
            Ok(()) = self.installs.changed() => self.stale = true,
            () = routes.wanted() => self.requested |= routes.take_reread(),
            () = tokio::time::sleep_until(reread_at.unwrap_or_else(Instant::now)),
                if reread_at.is_some() => {}
            _ = self.poll.tick(), if pending => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExecutionConfig, execution::BackendModels};

    /// A listing asks for the installed models to be read again: at once
    /// the first time, then once the interval since the last read has
    /// passed, with no second request. An install the daemon finished is
    /// read at once.
    #[tokio::test]
    async fn a_listing_has_the_installed_models_read_at_most_once_per_interval() {
        let config = ExecutionConfig::for_backend(
            quip_models::EndpointConfig::new("http://127.0.0.1:1/v1/chat/completions").unwrap(),
            BackendModels::omlx(quip_models::catalog::catalog_entry("qwen4-abliterated").unwrap()),
            "/fixture/quip-exec".into(),
        )
        .unwrap();
        let routes = Arc::new(EngineRoutes::unpublished(&config));
        let (installs, receiver) = watch::channel(0);
        let mut inventory = InventoryWatch::new(receiver, Some(routes.clone()));
        inventory.interval = Duration::from_millis(200);
        assert!(!inventory.take_stale());
        routes.request_reread();
        inventory.changed().await;
        assert!(inventory.take_stale());

        let read = Instant::now();
        routes.request_reread();
        inventory.changed().await;
        assert!(!inventory.take_stale());
        inventory.changed().await;
        assert!(read.elapsed() >= inventory.interval);
        assert!(inventory.take_stale());
        assert!(!inventory.take_stale());

        installs.send_modify(|count| *count += 1);
        inventory.changed().await;
        assert!(inventory.take_stale());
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
