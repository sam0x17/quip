//! Idle release for the managed llama.cpp router.
//!
//! llama.cpp's sleep mode frees the weights but keeps the child `llama-server`
//! process resident with its CUDA context and part of its VRAM. A shared GPU
//! needs that memory back, so the preset disables sleep and this controller is
//! the only idle mechanism. Once no Quip inference lease has existed for the
//! configured period and the router reports no processing or deferred work,
//! it asks the router to unload the model. The router stops the child process,
//! and the next request loads the model again.
//!
//! Clients can also send requests to the router directly, for example a
//! benchmark with the router's key. Their work holds no Quip lease, so the
//! controller compares what the router reports at each check with what it
//! reported when the idle period began: a change in the worker's prompt or
//! generated token totals, or a load Quip did not request, restarts the idle
//! period instead of unloading a model in use.

#[cfg(test)]
mod tests;

use super::{LlamaError, ModelState, Router, TokenCounters};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{OwnedRwLockReadGuard, RwLock, watch},
    time::{Instant, sleep, sleep_until, timeout},
};

/// The router waits 10 seconds for a requested unload before killing the child.
const UNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
const UNLOAD_POLL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy)]
struct ActivityState {
    leases: usize,
    /// When the last lease ended or the router last showed work outside
    /// Quip's leases.
    last_activity: Instant,
    unloading: bool,
}

/// Inference leases issued by the gate. They cover queued, loading and active
/// requests. An unload starts only while no lease exists; a lease taken during
/// an unload waits in dispatch until the router has finished it.
pub(super) struct Activity(watch::Sender<ActivityState>);

impl Activity {
    pub fn new() -> Arc<Self> {
        let state = ActivityState {
            leases: 0,
            last_activity: Instant::now(),
            unloading: false,
        };
        Arc::new(Self(watch::channel(state).0))
    }

    pub fn lease(self: &Arc<Self>) -> ActivityLease {
        self.0.send_modify(|state| state.leases += 1);
        ActivityLease(self.clone())
    }

    /// Wait for an idle unload in progress, so a new request cannot reach the
    /// exiting child process.
    pub async fn settled(&self) {
        let mut state = self.0.subscribe();
        // The sender lives as long as `self`, so the channel cannot close here.
        let _ = state.wait_for(|state| !state.unloading).await;
    }

    #[cfg(test)]
    pub fn leases(&self) -> usize {
        self.0.borrow().leases
    }

    /// Router work outside Quip's leases restarts the idle period.
    fn touch(&self) {
        self.0
            .send_modify(|state| state.last_activity = Instant::now());
    }

    fn begin_unload(
        self: &Arc<Self>,
        idle: Duration,
        transition: OwnedRwLockReadGuard<()>,
    ) -> Option<UnloadGuard> {
        let now = Instant::now();
        self.0
            .send_if_modified(|state| {
                let ready = state.leases == 0
                    && !state.unloading
                    && now.saturating_duration_since(state.last_activity) >= idle;
                state.unloading |= ready;
                ready
            })
            .then(|| UnloadGuard {
                activity: self.clone(),
                transition: Some(transition),
            })
    }
}

pub(super) struct ActivityLease(Arc<Activity>);

impl Drop for ActivityLease {
    fn drop(&mut self) {
        self.0.0.send_modify(|state| {
            state.leases -= 1;
            state.last_activity = Instant::now();
        });
    }
}

/// Dropping the guard, including when the controller task is aborted,
/// releases requests waiting in dispatch.
struct UnloadGuard {
    activity: Arc<Activity>,
    transition: Option<OwnedRwLockReadGuard<()>>,
}

impl Drop for UnloadGuard {
    fn drop(&mut self) {
        // A stop waiting for the unload must find the transition free.
        self.transition.take();
        self.activity.0.send_modify(|state| state.unloading = false);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Release {
    /// The router reported the model unloaded, so its child process exited.
    Unloaded,
    /// Router activity outside Quip's leases kept the model loaded.
    Busy,
}

/// What the router reported at one check, for telling its own activity apart
/// from Quip's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Observation {
    /// A worker was loaded, loading or sleeping.
    running: bool,
    /// The loaded worker's token totals, when `/metrics` reported them.
    tokens: Option<TokenCounters>,
}

impl Observation {
    /// Whether the router did work between two checks with no Quip lease in
    /// between: a worker appeared, which only a load Quip did not request can
    /// start, or the worker's token totals changed. Unknown readings, such as
    /// an unreadable `/metrics`, show nothing.
    pub fn shows_activity_since(&self, before: &Self) -> bool {
        (!before.running && self.running)
            || matches!((before.tokens, self.tokens), (Some(before), Some(after)) if before != after)
    }
}

impl Router {
    /// The model's state and the loaded worker's token totals, or `None`
    /// when the router cannot be read.
    pub async fn observe(&self) -> Option<Observation> {
        let state = self.state().await.ok()?;
        let tokens = if state == ModelState::Loaded && self.verify().is_ok() {
            self.control
                .metrics(&self.model_id)
                .await
                .ok()
                .and_then(|metrics| metrics.tokens)
        } else {
            None
        };
        Some(Observation {
            running: matches!(
                state,
                ModelState::Loaded | ModelState::Loading | ModelState::Sleeping
            ),
            tokens,
        })
    }

    /// Unload the model when the router confirms it has no work, then wait
    /// until the router reports that the child process has exited.
    pub async fn release(&self) -> Result<Release, LlamaError> {
        match self.state().await? {
            ModelState::Unloaded | ModelState::Failed { .. } => return Ok(Release::Unloaded),
            ModelState::Loading => return Ok(Release::Busy),
            ModelState::Loaded => {
                self.verify()?;
                if self.control.requests(&self.model_id).await? != (0, 0) {
                    return Ok(Release::Busy);
                }
            }
            // A sleeping child holds no requests; any request wakes it first.
            ModelState::Sleeping => {}
        }
        self.verify()?;
        self.control.unload(&self.model_id).await?;
        timeout(UNLOAD_TIMEOUT, async {
            loop {
                match self.state().await {
                    Ok(ModelState::Unloaded | ModelState::Failed { .. }) => {
                        return Ok(Release::Unloaded);
                    }
                    // Only a request from outside Quip's gate can start a load here.
                    Ok(ModelState::Loading) => return Ok(Release::Busy),
                    Ok(ModelState::Loaded | ModelState::Sleeping)
                    | Err(LlamaError::Starting | LlamaError::Unreachable) => {}
                    Err(error) => return Err(error),
                }
                sleep(UNLOAD_POLL).await;
            }
        })
        .await
        .map_err(|_| LlamaError::ShutdownTimeout)?
    }
}

/// Run until aborted. Each check happens one idle period after the later of
/// the last activity and the end of the previous check. A release holds a
/// shared transition guard, so it never overlaps a prepared engine stop.
pub(super) async fn run(
    activity: Arc<Activity>,
    transition: Arc<RwLock<()>>,
    router: Router,
    idle: Duration,
) {
    let mut changes = activity.0.subscribe();
    let mut last_check = Instant::now();
    // The router's state when the current idle period began, and when that
    // was. Quip's own loads and requests happen under leases, which end
    // before this is read, so a later change is work outside Quip.
    let mut baseline: Option<(Instant, Option<Observation>)> = None;
    loop {
        let state = *changes.borrow_and_update();
        if state.leases > 0 || state.unloading {
            if changes.changed().await.is_err() {
                return;
            }
            continue;
        }
        if baseline
            .as_ref()
            .is_none_or(|(since, _)| *since != state.last_activity)
        {
            baseline = Some((state.last_activity, router.observe().await));
            // A lease may have started while the router was read.
            continue;
        }
        let due = state.last_activity.max(last_check) + idle;
        tokio::select! {
            () = sleep_until(due) => {}
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
                continue;
            }
        }
        last_check = Instant::now();
        if let (Some((_, Some(before))), Some(now)) = (&baseline, router.observe().await)
            && now.shows_activity_since(before)
        {
            // The baseline follows the new idle period.
            activity.touch();
            continue;
        }
        let Ok(held) = transition.clone().try_read_owned() else {
            continue;
        };
        if let Some(_unloading) = activity.begin_unload(idle, held) {
            // A failed check leaves the model as it is. The next period retries.
            let _ = router.release().await;
            last_check = Instant::now();
            baseline = None;
        }
    }
}
