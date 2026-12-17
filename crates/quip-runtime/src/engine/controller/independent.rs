//! Exercise planned, same-model worker replacement with the real route queue.
//! Independent workers remain private until paired capacity is verified.
use super::*;
use crate::engine::llama::{DispatchError, Group, Handoff, Registration};
use std::result::Result;

pub(super) struct Source {
    group: Arc<Group>,
    activity: Arc<GenerationActivity>,
    health: Arc<HealthMonitor>,
    limit: u64,
}

pub(super) struct Waiting {
    source: Source,
    order: Registration,
    window: u64,
}

fn too_large(window: u64) -> String {
    format!(
        "This chat needs a worker with at least {window} context tokens. Its saved window is unchanged."
    )
}

impl Source {
    fn validate(&self, model: &str, window: u64) -> Result<(), String> {
        if self.group.model != model {
            return Err("The requested model has no matching worker.".into());
        }
        if self.limit < window
            || (self.health.tracks(model) && self.health.cap().is_some_and(|cap| cap < window))
        {
            return Err(too_large(window));
        }
        Ok(())
    }

    pub(super) fn register(
        self,
        session: SessionId,
        private: bool,
        model: &str,
        requested: Option<u64>,
        turn: RouteTurn,
    ) -> Result<Waiting, String> {
        let window = requested.unwrap_or(self.limit);
        self.validate(model, window)?;
        let order = self.group.register(session, private, turn, window)?;
        Ok(Waiting {
            source: self,
            order,
            window,
        })
    }
}

impl EngineRoutes {
    pub(super) fn worker_source(&self, model: &str) -> Option<Source> {
        let routes = self.current.lock().expect("engine routes mutex");
        let current = routes.as_ref()?;
        let group = current.inference.workers.clone()?;
        let (_, choices) = current.capacity.of(model);
        Some(Source {
            group,
            activity: current.activity.clone(),
            limit: choices.effective(None),
            health: current
                .capacity
                .other_health(model)
                .unwrap_or(&self.health)
                .clone(),
        })
    }

    pub(super) async fn assign_worker(
        &self,
        wait: Waiting,
        owner: (SessionId, Option<RunId>, bool),
        model: &str,
        claim: removal::Claim,
    ) -> Routing {
        let Waiting {
            mut source,
            mut order,
            window,
        } = wait;
        loop {
            let result = tokio::select! {
                biased;
                () = source.activity.revoked.cancelled() => {
                    if !source.group.handed_off() {
                        return None.into();
                    }
                    Err(DispatchError::Replaced)
                }
                () = source.health.wait_until_too_large(model, window) => {
                    return Routing::Blocked(too_large(window));
                }
                result = source.group.assign_registered(&mut order) => result,
            };
            match result {
                Err(DispatchError::Replaced) => {
                    // Only the previous group can transfer this rank. A
                    // normal stop, or a group without its ordering, fails.
                    let _transition = self.transition.lock().await;
                    if self.removals.withdrawn(model) {
                        return Routing::Blocked(format!(
                            "{model} was removed. Choose an installed model."
                        ));
                    }
                    if let Some(reason) = self.refusal(model) {
                        return Routing::Blocked(reason);
                    }
                    let Some(next) = self.worker_source(model) else {
                        return None.into();
                    };
                    if Arc::ptr_eq(&next.activity, &source.activity)
                        || self.temporary_window()
                        || self.retiring_fixed()
                        || !self.capacity().serves(model)
                    {
                        return None.into();
                    }
                    if let Err(reason) = next.validate(model, window) {
                        return Routing::Blocked(reason);
                    }
                    source = next;
                }
                Err(DispatchError::Blocked(reason)) => return Routing::Blocked(reason),
                Ok((provider, gate)) => {
                    // A granted row prevents handoff even before publication.
                    let route =
                        self.assign_route(owner, model, Some(window), claim, |generation, _| {
                            Arc::ptr_eq(&source.activity, &generation.activity)
                                .then(|| ManagedRoute::worker(provider, gate))
                        });
                    if route.is_none()
                        && let Err(reason) = source.validate(model, window)
                    {
                        return Routing::Blocked(reason);
                    }
                    return route.into();
                }
            }
        }
    }

    /// The owner must finish retiring and joining the old group and
    /// validate the new one inside rebuild. No order is inherited on error.
    pub(in crate::engine) async fn replace_workers(
        &self,
        old: &Arc<Group>,
        rebuild: impl AsyncFnOnce() -> Result<(Arc<Group>, Arc<GenerationCapacity>), String>,
    ) -> Result<bool, String> {
        let _transition = self.transition.lock().await;
        let handoff: Handoff = {
            let current = self.current.lock().expect("engine routes mutex");
            let Some(group) = current.as_ref().and_then(|g| g.inference.workers.as_ref()) else {
                return Ok(false);
            };
            if !Arc::ptr_eq(group, old) {
                return Ok(false);
            }
            let Some(handoff) = group.handoff() else {
                return Ok(false);
            };
            handoff
        };
        self.withdraw_generation();
        let generation = *self.generations.borrow();
        let (next, capacity) = rebuild().await?;
        if *self.generations.borrow() != generation
            || self.removals.withdrawn(&old.model)
            || !capacity.serves(&old.model)
        {
            return Err("The engine changed during worker replacement.".into());
        }
        next.adopt(handoff)?;
        self.publish_generation(ManagedInference::independent(next), capacity, true);
        Ok(true)
    }
}
