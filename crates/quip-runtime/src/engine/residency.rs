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

use quip_types::SessionId;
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

/// How many times an unload is tried before the gate goes on without it.
const UNLOAD_ATTEMPTS: u32 = 3;
/// The pause between unload attempts.
const UNLOAD_RETRY: Duration = Duration::from_secs(1);

pub(crate) type UnloadFuture<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

/// Unloads one model from the engine and answers once its memory is free.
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
    max_wait: Duration,
    linger: Duration,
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
    /// Requests waiting to be admitted, oldest first.
    waiting: Vec<Waiter>,
    /// When each chat's last request on the resident model ended.
    recent: HashMap<SessionId, Instant>,
    /// When the resident model's last request ended, while none is active.
    idle_since: Option<Instant>,
    next_waiter: u64,
}

struct Waiter {
    id: u64,
    model: String,
    session: SessionId,
    since: Instant,
}

/// What one waiting request does next.
enum Step {
    Admitted,
    /// Unload this model; the request waits for it.
    Unload(String),
    /// Wait for a change, or until this instant passes.
    Wait(Option<Instant>),
}

impl Residency {
    /// The residency of a generation that unloads a model with `unload`
    /// and, with `idle`, unloads a model idle that long by itself.
    pub(crate) fn new(unload: Arc<dyn Unload>, idle: Option<Duration>) -> Arc<Self> {
        Self::build(unload, SWITCH_MAX_WAIT, SWITCH_LINGER, idle)
    }

    /// A gate with its own bounds, for tests that cannot wait minutes.
    #[cfg(test)]
    pub(crate) fn with_bounds(
        unload: Arc<dyn Unload>,
        max_wait: Duration,
        linger: Duration,
    ) -> Arc<Self> {
        Self::build(unload, max_wait, linger, None)
    }

    fn build(
        unload: Arc<dyn Unload>,
        max_wait: Duration,
        linger: Duration,
        idle: Option<Duration>,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            changed: Notify::new(),
            unload,
            max_wait,
            linger,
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

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("residency mutex")
    }

    /// Wait until a request of `session` for `model` may be sent, unloading
    /// another model when it is its turn. The admission lasts until the
    /// returned value drops, which the request keeps until its reply ends.
    /// Dropping this future gives up the request's place.
    pub(crate) async fn admit(self: &Arc<Self>, model: &str, session: SessionId) -> Admission {
        let id = {
            let mut state = self.lock();
            let id = state.next_waiter;
            state.next_waiter += 1;
            state.waiting.push(Waiter {
                id,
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
            match self.step(id) {
                Step::Admitted => {
                    place.id = None;
                    // Other requests for the same model may follow it in.
                    self.changed.notify_waiters();
                    return Admission {
                        residency: self.clone(),
                        model: model.to_owned(),
                        session,
                    };
                }
                Step::Unload(model) => self.spawn_unload(model),
                Step::Wait(None) => notified.await,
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
        if state.switching {
            return Step::Wait(None);
        }
        let Some(position) = state.waiting.iter().position(|waiter| waiter.id == id) else {
            return Step::Wait(None);
        };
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
                .find(|waiter| state.resident.as_deref() != Some(waiter.model.as_str()))
                .map(|waiter| (waiter.model.clone(), waiter.since))
        };
        let admit = |state: &mut State| {
            state.waiting.remove(position);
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
    /// leaves the engine half switched. Afterwards nothing is resident, and
    /// every waiter decides again.
    fn spawn_unload(self: &Arc<Self>, model: String) {
        let residency = self.clone();
        tokio::spawn(async move {
            let mut attempt = 1;
            loop {
                match residency.unload.unload(&model).await {
                    Ok(()) => break,
                    Err(error) if attempt >= UNLOAD_ATTEMPTS => {
                        eprintln!(
                            "quip: could not unload {model} before loading another model: {error}"
                        );
                        break;
                    }
                    Err(_) => {
                        attempt += 1;
                        tokio::time::sleep(UNLOAD_RETRY).await;
                    }
                }
            }
            {
                let mut state = residency.lock();
                state.switching = false;
                state.resident = None;
                state.recent.clear();
                state.idle_since = None;
            }
            residency.changed.notify_waiters();
        });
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

/// A waiting request's place in line, which it gives up when dropped.
struct Place<'a> {
    residency: &'a Arc<Residency>,
    id: Option<u64>,
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.residency
                .lock()
                .waiting
                .retain(|waiter| waiter.id != id);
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
