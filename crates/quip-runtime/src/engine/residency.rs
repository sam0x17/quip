//! Exclusive residency for a managed engine that serves several models.
//!
//! A generation can stage every installed model, but at most one of them is
//! loaded at a time: each curated model takes most of the memory budget, and
//! a capacity receipt measures one model alone. Before a request for another
//! model is sent, the gate waits until the loaded model has no request in
//! flight, then unloads it explicitly instead of leaving the backend to evict
//! it under memory pressure. The waiting request holds no reservation of the
//! loaded model, and its turn shows that the model is loading.
//!
//! Switching costs a full load, so the gate prefers the loaded model: a chat
//! whose last request on it ended a moment ago, such as one running the tools
//! that request called, keeps it for [`SWITCH_LINGER`], and a request for the
//! loaded model is admitted while another model waits, until the oldest
//! request for another model has waited [`SWITCH_MAX_WAIT`]. From then on new
//! requests for the loaded model wait, it drains, and the other model loads.
//! Two chats on two models therefore alternate in bursts within that bound
//! instead of reloading at every request.
//!
//! No other model loads while the unloaded one may still hold its memory.
//! An engine that is still loading the model or ending its requests is
//! asked again until it frees it, within the same bound. If the unload
//! still has not freed the model by then, or the engine refuses it, the
//! model stays resident and the requests waiting for another model end
//! with the reason, which their turns show; the next one tries again.

use quip_agent::executor::name_route_wait;
use quip_types::{SessionId, TurnWait};
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Notify, time::Instant};

/// How long the oldest request for a model that is not loaded may wait
/// before the loaded model takes no new requests (design section 7.4).
pub(crate) const SWITCH_MAX_WAIT: Duration = Duration::from_secs(120);

/// How long the loaded model stays for a chat whose last request on it
/// ended, before a request for another model may unload it. It covers the
/// tool calls between a turn's requests, which are short next to a load.
pub(crate) const SWITCH_LINGER: Duration = Duration::from_secs(10);

/// How many times an unload the engine fails is tried before the requests
/// waiting for another model end.
const UNLOAD_ATTEMPTS: u32 = 3;
/// The pause before an unload is asked again.
const UNLOAD_RETRY: Duration = Duration::from_secs(1);

/// Why an unload has not freed the model's memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UnloadError {
    /// The engine frees the model once it has finished loading it or ending
    /// its requests, so it is asked again.
    Pending(String),
    /// The engine refused or failed the unload.
    Failed(String),
}

pub(crate) type UnloadFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(), UnloadError>> + Send + 'a>>;

/// Unloads one model from the engine and answers once its memory is free.
/// An engine that has stopped holds no model, so its unload succeeds.
pub(crate) trait Unload: Send + Sync {
    fn unload<'a>(&'a self, model: &'a str) -> UnloadFuture<'a>;
}

/// The unload of an engine that serves one model, which never switches.
pub(crate) struct NoUnload;

impl Unload for NoUnload {
    fn unload<'a>(&'a self, _model: &'a str) -> UnloadFuture<'a> {
        Box::pin(async { Ok(()) })
    }
}

/// The residency of one engine generation's models.
pub(crate) struct Residency {
    state: Mutex<State>,
    changed: Notify,
    unload: Arc<dyn Unload>,
    /// How long the oldest request for another model waits before the
    /// loaded model takes no new requests, and how long an unload may stay
    /// pending.
    max_wait: Duration,
    linger: Duration,
    /// The pause before an unload is asked again.
    retry: Duration,
    /// How long the engine keeps an idle model loaded, when it unloads
    /// models by itself.
    idle: Option<Duration>,
}

#[derive(Default)]
struct State {
    /// The model the engine has loaded or is loading: the one Quip last
    /// admitted requests for, until it unloads it. The backend's own idle
    /// unload is not followed.
    resident: Option<String>,
    /// An unload is running, and nothing is admitted until it ends.
    switching: bool,
    /// Admitted requests that have not ended, by model.
    active: HashMap<String, usize>,
    /// A full-window request has the entire memory budget until its
    /// inference lease drops, even on an engine with several aliases.
    exclusive: bool,
    /// Requests waiting to be admitted, oldest first.
    waiting: Vec<Waiter>,
    /// Requests that waited for a model that could not load because the
    /// resident one did not unload, by waiter, with what their turns show.
    refused: HashMap<u64, String>,
    /// When each chat's last request on the resident model ended.
    recent: HashMap<SessionId, Instant>,
    /// When the resident model's last request ended, while none is active.
    idle_since: Option<Instant>,
    next_waiter: u64,
}

struct Waiter {
    id: u64,
    exclusive: bool,
    model: String,
    session: SessionId,
    since: Instant,
}

/// What one waiting request does next.
enum Step {
    Admitted,
    Queued(u32),
    /// The resident model did not unload, so this request's model cannot
    /// load: the request ends with this state.
    Refused(String),
    /// Unload this model; the request waits for it.
    Unload(String),
    /// Wait for a change, or until this instant passes.
    Wait(Option<Instant>),
}

impl Residency {
    /// The residency of a generation that unloads a model with `unload`
    /// and, with `idle`, unloads a model idle that long by itself.
    pub(crate) fn new(unload: Arc<dyn Unload>, idle: Option<Duration>) -> Arc<Self> {
        Self::build(unload, SWITCH_MAX_WAIT, SWITCH_LINGER, UNLOAD_RETRY, idle)
    }

    /// A gate with its own bounds and a short pause between unload
    /// attempts, for tests that cannot wait minutes.
    #[cfg(test)]
    pub(crate) fn with_bounds(
        unload: Arc<dyn Unload>,
        max_wait: Duration,
        linger: Duration,
    ) -> Arc<Self> {
        Self::build(unload, max_wait, linger, Duration::from_millis(20), None)
    }

    fn build(
        unload: Arc<dyn Unload>,
        max_wait: Duration,
        linger: Duration,
        retry: Duration,
        idle: Option<Duration>,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            changed: Notify::new(),
            unload,
            max_wait,
            linger,
            retry,
            idle,
        })
    }

    /// The model the engine has loaded or is loading, as far as Quip knows:
    /// the one it last admitted a request for, unless it unloaded it since
    /// or the engine's idle timeout has passed since its last request.
    pub(crate) fn resident(&self) -> Option<String> {
        let state = self.lock();
        let idled = self
            .idle
            .zip(state.idle_since)
            .is_some_and(|(idle, since)| since.elapsed() >= idle);
        state.resident.clone().filter(|_| !idled)
    }

    /// Relative to the daemon's clock. An idle terminal must never acquire
    /// a lease or restart the idle timer just to draw its countdown.
    pub(crate) fn model_load(&self, model: &str) -> quip_types::ModelLoad {
        use quip_types::ModelLoad;
        let state = self.lock();
        if state.resident.as_deref() != Some(model) {
            return ModelLoad::Unloaded;
        }
        if state.switching {
            return ModelLoad::Unloading;
        }
        let Some(since) = state.idle_since else {
            return ModelLoad::Active;
        };
        let Some(period) = self.idle else {
            return ModelLoad::Loaded;
        };
        let remaining_ms = period.saturating_sub(since.elapsed()).as_millis() as u64;
        if remaining_ms == 0 {
            ModelLoad::IdleExpired
        } else {
            ModelLoad::Idle { remaining_ms }
        }
    }

    /// A capacity estimate cannot rely on a model switch. Unlike an
    /// inspection, the first request on a fresh engine is eligible.
    pub(super) fn can_start(&self, model: &str) -> bool {
        let state = self.lock();
        !state.switching
            && !state.exclusive
            && state.waiting.is_empty()
            && state.resident.as_deref().is_none_or(|id| id == model)
    }

    /// A background inspection never joins the admission queue, delays a
    /// model switch, or tries to count across the engine's idle deadline.
    pub(crate) fn can_inspect(&self, model: &str, budget: Duration) -> bool {
        let state = self.lock();
        state.resident.as_deref() == Some(model)
            && !state.switching
            && !state.waiting.iter().any(|waiter| waiter.model != model)
            && self
                .idle
                .zip(state.idle_since)
                .is_none_or(|(idle, since)| since.elapsed().saturating_add(budget) < idle)
    }

    /// How long the engine keeps an idle model loaded, when it unloads
    /// models by itself.
    #[cfg(test)]
    pub(crate) fn idle(&self) -> Option<Duration> {
        self.idle
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("residency mutex")
    }

    #[cfg(test)]
    async fn admit(self: &Arc<Self>, model: &str, session: SessionId) -> Result<Admission, String> {
        self.admit_window(model, session, false).await
    }

    /// Wait until a request of `session` for `model` may be sent, unloading
    /// another model when it is its turn. The admission lasts until the
    /// returned value drops, which the request keeps until its reply ends.
    /// Dropping this future gives up the request's place. The error is the
    /// state the request's turn shows when the loaded model would not
    /// unload, so `model` could not load.
    pub(crate) async fn admit_window(
        self: &Arc<Self>,
        model: &str,
        session: SessionId,
        exclusive: bool,
    ) -> Result<Admission, String> {
        let id = {
            let mut state = self.lock();
            let id = state.next_waiter;
            state.next_waiter += 1;
            state.waiting.push(Waiter {
                id,
                exclusive,
                model: model.to_owned(),
                session,
                since: Instant::now(),
            });
            id
        };
        let mut place = Place {
            residency: self,
            id: Some(id),
        };
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let step = self.step(id);
            name_route_wait(match &step {
                Step::Queued(ahead) => TurnWait::queued(*ahead),
                _ => TurnWait::Model,
            });
            match step {
                Step::Admitted => {
                    place.id = None;
                    // Other requests for the same model may follow it in.
                    self.changed.notify_waiters();
                    return Ok(Admission {
                        residency: self.clone(),
                        model: model.to_owned(),
                        session,
                    });
                }
                Step::Refused(state) => {
                    place.id = None;
                    return Err(state);
                }
                Step::Unload(model) => self.spawn_unload(model),
                Step::Wait(None) | Step::Queued(_) => notified.await,
                Step::Wait(Some(deadline)) => {
                    tokio::select! {
                        () = notified => {}
                        () = tokio::time::sleep_until(deadline) => {}
                    }
                }
            }
        }
    }

    /// Decide for waiter `id` under the lock, and record the decision.
    fn step(&self, id: u64) -> Step {
        let mut state = self.lock();
        if let Some(refused) = state.refused.remove(&id) {
            return Step::Refused(refused);
        }
        if state.switching {
            return Step::Wait(None);
        }
        let Some(position) = state.waiting.iter().position(|waiter| waiter.id == id) else {
            return Step::Wait(None);
        };
        // Only the prefix before the first exclusive request may batch.
        // At the head it drains the active calls and runs alone. A younger
        // request for another model cannot force that prefix to drain or
        // it could prevent the head from being admitted at all.
        let barrier = state.waiting.iter().position(|waiter| waiter.exclusive);
        let exclusive = state.waiting[position].exclusive;
        if state.exclusive
            || barrier.is_some_and(|first| position > first)
            || (exclusive && (position != 0 || !state.active.is_empty()))
        {
            return Step::Queued(u32::try_from(position).unwrap_or(u32::MAX));
        }
        let batch = barrier.unwrap_or(state.waiting.len()).max(1);
        let now = Instant::now();
        let (model, session) = {
            let waiter = &state.waiting[position];
            (waiter.model.clone(), waiter.session)
        };
        // The oldest request for a model other than the resident one.
        let other = |state: &State| {
            state
                .waiting
                .iter()
                .take(batch)
                .find(|waiter| state.resident.as_deref() != Some(waiter.model.as_str()))
                .map(|waiter| (waiter.model.clone(), waiter.since))
        };
        let admit = |state: &mut State| {
            state.waiting.remove(position);
            state.exclusive = exclusive;
            *state.active.entry(model.clone()).or_default() += 1;
            state.resident = Some(model.clone());
            state.recent.remove(&session);
            state.idle_since = None;
            Step::Admitted
        };
        match state.resident.clone() {
            // Nothing is loaded: the oldest waiting request's model loads.
            None => {
                if state
                    .waiting
                    .first()
                    .is_some_and(|first| first.model == model)
                {
                    admit(&mut state)
                } else {
                    Step::Wait(None)
                }
            }
            Some(resident) if resident == model => {
                // A request for another model that waited its bound stops
                // new requests here, so the resident model drains.
                let starved = other(&state)
                    .is_some_and(|(_, since)| now.duration_since(since) >= self.max_wait);
                if starved {
                    Step::Wait(None)
                } else {
                    admit(&mut state)
                }
            }
            Some(resident) => {
                if state.active.get(&resident).copied().unwrap_or(0) > 0 {
                    return Step::Wait(None);
                }
                let Some((next, since)) = other(&state) else {
                    return Step::Wait(None);
                };
                if next != model {
                    return Step::Wait(None);
                }
                // A chat that used the resident model a moment ago may be
                // between two of its requests, unless the bound has passed.
                let bound = since + self.max_wait;
                let lingering = state
                    .recent
                    .iter()
                    .filter(|(chat, _)| **chat != session)
                    .map(|(_, ended)| *ended + self.linger)
                    .filter(|until| *until > now)
                    .max();
                match lingering {
                    Some(until) if now < bound => Step::Wait(Some(until.min(bound))),
                    _ => {
                        state.switching = true;
                        Step::Unload(resident)
                    }
                }
            }
        }
    }

    /// Unload `model` on a task of its own, so a waiter that gives up never
    /// leaves the engine half switched. Once the unload has freed the model
    /// nothing is resident, and every waiter decides again. If it has not,
    /// the model stays resident and the requests waiting for another model
    /// end with the reason.
    fn spawn_unload(self: &Arc<Self>, model: String) {
        let residency = self.clone();
        tokio::spawn(async move {
            let unloaded = residency.unload_until_free(&model).await;
            {
                let mut state = residency.lock();
                state.switching = false;
                match unloaded {
                    Ok(()) => {
                        state.resident = None;
                        state.recent.clear();
                        state.idle_since = None;
                    }
                    Err(reason) => {
                        eprintln!(
                            "quip: could not unload {model} before loading another model: \
                             {reason}; it stays loaded"
                        );
                        let State {
                            waiting, refused, ..
                        } = &mut *state;
                        waiting.retain(|waiter| {
                            if waiter.model == model {
                                return true;
                            }
                            refused.insert(waiter.id, refusal(&model, &waiter.model, &reason));
                            false
                        });
                    }
                }
            }
            residency.changed.notify_waiters();
        });
    }

    /// Ask the engine to unload `model` until it has freed it: again while
    /// the engine is still loading it or ending its requests, within the
    /// switch bound, and up to [`UNLOAD_ATTEMPTS`] times while it fails.
    async fn unload_until_free(&self, model: &str) -> Result<(), String> {
        let started = Instant::now();
        let mut failures = 0;
        loop {
            match self.unload.unload(model).await {
                Ok(()) => return Ok(()),
                Err(UnloadError::Pending(reason)) if started.elapsed() >= self.max_wait => {
                    return Err(reason);
                }
                Err(UnloadError::Pending(_)) => {}
                Err(UnloadError::Failed(reason)) => {
                    failures += 1;
                    if failures >= UNLOAD_ATTEMPTS {
                        return Err(reason);
                    }
                }
            }
            tokio::time::sleep(self.retry).await;
        }
    }

    /// One admitted request of `session` for `model` ended.
    fn release(&self, model: &str, session: SessionId) {
        {
            let mut state = self.lock();
            if let Some(count) = state.active.get_mut(model) {
                *count -= 1;
                if *count == 0 {
                    state.active.remove(model);
                }
            }
            if state.active.is_empty() {
                state.exclusive = false;
            }
            if state.resident.as_deref() == Some(model) {
                let now = Instant::now();
                let linger = self.linger;
                state.recent.retain(|_, ended| *ended + linger > now);
                state.recent.insert(session, now);
                if !state.active.contains_key(model) {
                    state.idle_since = Some(now);
                }
            }
        }
        self.changed.notify_waiters();
    }
}

/// The state a request for `wanted` shows when `resident` did not unload
/// for it, for `reason`.
fn refusal(resident: &str, wanted: &str, reason: &str) -> String {
    format!(
        "Quip could not unload {resident} to load {wanted}: {reason}. The engine keeps one \
         model loaded at a time, so {resident} stays loaded; try again shortly, or choose \
         {resident} in /model."
    )
}

/// A waiting request's place in line, which it gives up when dropped.
struct Place<'a> {
    residency: &'a Arc<Residency>,
    id: Option<u64>,
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            {
                let mut state = self.residency.lock();
                state.waiting.retain(|waiter| waiter.id != id);
                state.refused.remove(&id);
            }
            self.residency.changed.notify_waiters();
        }
    }
}

/// An admitted request, which keeps its model loaded until it drops.
pub(crate) struct Admission {
    residency: Arc<Residency>,
    model: String,
    session: SessionId,
}

impl Drop for Admission {
    fn drop(&mut self) {
        self.residency.release(&self.model, self.session);
    }
}

#[cfg(test)]
mod tests;
