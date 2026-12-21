//! A lone, explicitly small chat can leave the other cards free. The
//! ordinary catalog remains installed throughout. Small requests can
//! share the healthy device when the split would wait on another GPU.
use super::*;
use crate::engine::linux_managed::{
    copies::Copies,
    single::{SingleCard, SingleFailure},
};

enum Placement {
    One(SingleCard),
    Many(Box<Copies>),
}

impl Placement {
    fn accepts(&self, waiters: u64) -> bool {
        match self {
            Self::One(card) => waiters == 1 || card.blocked,
            Self::Many(_) => true,
        }
    }
}

const SMALL: u64 = 131_072;
const RETRY: Duration = Duration::from_secs(30);

impl EngineRoutes {
    pub(in crate::engine::controller) fn restore_single(&self) {
        self.retire_single(false);
    }

    pub(in crate::engine::controller) fn retire_single(&self, pressure: bool) {
        let mut current = self.current.lock().expect("engine routes mutex");
        if let Some(generation) = current
            .as_mut()
            .filter(|g| matches!(g.profile, Profile::SingleCard | Profile::Copies))
        {
            generation.profile = Profile::Draining;
            self.gpus.release_split();
            self.windows.reselect.store(pressure, Ordering::Release);
            // Only admission futures poll this signal. A stream that
            // already dispatched retains its lease until it finishes.
            generation.activity.retiring.cancel();
            self.wanted.notify_one();
        }
    }

    pub(in crate::engine::controller) fn accepts_single(
        &self,
        model: &str,
        requested: Option<u64>,
    ) -> bool {
        // The picker stores the ordinary default as None. Resolve that
        // against the catalog even while a temporary worker is serving.
        // Never clamp a larger explicit request to the smaller device.
        let fits = match requested {
            Some(tokens) => (1..=SMALL).contains(&tokens),
            None => self.capacity().of(model).1.effective(None) == SMALL,
        };
        fits && self.single_model(model)
    }

    pub(in crate::engine::controller) fn single_model(&self, model: &str) -> bool {
        let catalog = self.capacity();
        (model.is_empty() || catalog.serves(model) && catalog.is_configured(model))
            && !self.removals.withdrawn(model)
            && self.health_cap(&catalog, model).is_none()
    }

    // Check while holding the transition and the head ticket. An
    // incompatible window must never be clamped to a smaller worker.
    pub(in crate::engine::controller) fn check_single_demand(
        &self,
        model: &str,
        requested: Option<u64>,
        competing: bool,
    ) {
        let profile = self
            .current
            .lock()
            .expect("engine routes mutex")
            .as_ref()
            .map(|g| (g.profile, g.capacity.capacity.limit));
        let incompatible = match profile {
            Some((Profile::Copies, window)) => {
                requested == Some(FULL_CONTEXT_TOKENS)
                    || !self.single_model(model)
                    || self.capacity().of(model).1.effective(requested) > window
            }
            Some((Profile::SingleCard, _)) => {
                !self.accepts_single(model, requested) || (!self.gpus.sharing() && competing)
            }
            _ => return,
        };
        if incompatible
            || self.gpus.pending()
            || self.gpus.tightened()
            || !self.inventory().added.is_empty()
        {
            self.restore_single();
        }
    }

    pub(in crate::engine::controller) fn placement_deferred(&self) -> bool {
        self.windows
            .backoff
            .lock()
            .expect("placement backoff")
            .is_some_and(|until| Instant::now() < until)
    }

    pub(in crate::engine::controller) fn small_request(
        &self,
        model: &str,
        requested: Option<u64>,
    ) -> bool {
        if requested == Some(FULL_CONTEXT_TOKENS)
            || !self.single_model(model)
            || self.small_worker()
            || self.temporary_window()
            || self.gpus.pending()
            || self.gpus.tightened()
            || self.dispatch_closed()
            || self.placement_deferred()
            || !self.inventory().added.is_empty()
            || self.local_activity() != (0, 0)
            || self.has_orphaned_rows()
            || self.retiring_fixed()
            || (self.resident().is_some() && !self.gpus.sharing())
        {
            return false;
        }
        let window = self.capacity().of(model).1.effective(requested);
        self.gpus.ordinary().is_some_and(|launch| {
            launch.might_copy(window)
                || ((requested.is_some() || self.gpus.sharing())
                    && self.accepts_single(model, requested)
                    && launch.used.len() > 1
                    && launch.limit.is_some_and(|limit| limit >= SMALL))
        })
    }

    fn deliver(&self, request: Request) {
        if request.reply.is_closed() {
            return;
        }
        // Releasing the split or restoring its worker can unpark an older
        // ticket after selection. Keep the same request behind it.
        if self.gpus.ahead((request.session, request.run)) {
            self.windows.put_back(Some(request));
            return;
        }
        let route = self.route_current(
            request.session,
            request.run,
            request.private,
            &request.model,
            request.requested,
            request.claim,
        );
        let _ = request.reply.send(route.into());
    }

    // If the split itself waits on a busy GPU during the cooldown,
    // don't strand its unsent ticket after a different card becomes
    // available. Successful dispatch disarms this deadline.
    pub(in crate::engine::controller) fn placement_retry(
        &self,
        model: &str,
        requested: Option<u64>,
    ) -> Option<Instant> {
        let deadline = (*self.windows.backoff.lock().expect("placement backoff"))?;
        (Instant::now() < deadline
            && self.accepts_single(model, requested)
            && !self.small_worker()
            && self.gpus.ordinary()?.used.len() > 1)
            .then_some(deadline)
    }

    pub(super) fn placement_backoff(&self) {
        *self.windows.backoff.lock().expect("placement backoff") = Some(Instant::now() + RETRY);
    }
}

impl Managed {
    // A missed optimization is not a failed chat. Keep the ordinary
    // process if possible and never give up the request's place in line.
    pub(super) async fn try_small(
        &mut self,
        paths: &RuntimePaths,
        request: Request,
    ) -> Result<SwapEnd> {
        let routes = self.routes.clone();
        let eligible = || {
            !request.reply.is_closed()
                && !routes.swap_stop_requested()
                && routes.small_request(&request.model, request.requested)
                && routes.gpus.window_allowed(&self.plan)
        };
        let EnginePlan::Llama(plan) = self.plan.as_ref() else {
            routes.deliver(request);
            return Ok(SwapEnd::Unchanged);
        };
        let Some(process) = self.process.as_mut() else {
            return Ok(SwapEnd::Unchanged);
        };
        if !eligible() {
            if routes.swap_stop_requested() || !routes.gpus.window_allowed(&self.plan) {
                routes.windows.put_back(Some(request));
            } else {
                routes.deliver(request);
            }
            return Ok(SwapEnd::Unchanged);
        }
        // A cached idle estimate cannot justify unloading warm weights.
        let cold = process.status().await.is_ok_and(|status| {
            status.is_some_and(|(_, activity)| {
                activity.loaded_models == 0
                    && activity.loading_models == 0
                    && activity.sleeping_models == 0
                    && activity.active_requests == 0
                    && activity.queued_requests == 0
            })
        });
        let selected = if cold && eligible() {
            let ordinary = routes.gpus.ordinary().expect("checked GPU set");
            let window = routes
                .capacity()
                .of(&request.model)
                .1
                .effective(request.requested);
            if let Some(copies) = plan.copies_for(&ordinary, window).await {
                Some(Placement::Many(Box::new(copies)))
            } else if routes.accepts_single(&request.model, request.requested)
                && (request.requested.is_some() || routes.gpus.sharing())
            {
                plan.single_card(&ordinary).await.map(Placement::One)
            } else {
                None
            }
        } else {
            None
        };
        let ready = if let Some(card) = selected
            && card.accepts(routes.windows.waiters())
            && eligible()
        {
            process
                .prepare_stop()
                .await
                .ok()
                .map(|permit| (card, permit))
        } else {
            None
        };
        if routes.swap_stop_requested()
            || request.reply.is_closed()
            || !routes.gpus.window_allowed(&self.plan)
            || routes.gpus.ahead((request.session, request.run))
        {
            routes.windows.put_back(Some(request));
            return Ok(SwapEnd::Unchanged);
        }
        let Some((card, permit)) = ready.filter(|_| eligible()) else {
            routes.placement_backoff();
            routes.gpus.release_split();
            routes.deliver(request);
            return Ok(SwapEnd::Unchanged);
        };

        routes.current.lock().expect("engine routes mutex").take();
        routes.windows.reset_deadlines();
        if process.stop_prepared(permit).await.is_err()
            && let Err(error) = process.force_stop().await
        {
            routes.revoke();
            return Err(error);
        }
        self.process = None;
        // Pressure may have changed while starting the cold router. Only
        // after its confirmed shutdown, try one fresh, different card.
        let mut card = card;
        let mut retried = false;
        let launch = loop {
            if request.reply.is_closed()
                || routes.swap_stop_requested()
                || !card.accepts(routes.windows.waiters())
                || !routes.gpus.window_allowed(&self.plan)
            {
                break None;
            }
            let previous = match &card {
                Placement::One(worker) => Some(worker.card.clone()),
                Placement::Many(_) => None,
            };
            let result = match card {
                Placement::Many(group) => plan
                    .launch_copies(paths, *group)
                    .await
                    .map(|pair| (pair, None)),
                Placement::One(mut single) => plan
                    .launch_single(paths, &mut single)
                    .await
                    .map(|pair| (pair, Some(single))),
            };
            match result {
                Ok(pair) => break Some(pair),
                Err(SingleFailure::Pressure) if !retried => {
                    let Some(ordinary) = routes.gpus.ordinary() else {
                        break None;
                    };
                    let Some(next) = plan.single_card(&ordinary).await else {
                        break None;
                    };
                    if previous.as_ref() == Some(&next.card) {
                        break None;
                    }
                    retried = true;
                    card = Placement::One(next);
                }
                Err(SingleFailure::Unavailable | SingleFailure::Pressure) => break None,
                Err(SingleFailure::Cleanup(error)) => {
                    routes.revoke();
                    return Err(error);
                }
            }
        };
        if let Some(((mut config, engine), single)) = launch {
            self.process = Some(ManagedEngine::Llama(Box::new(engine)));
            let capacity = Arc::new(GenerationCapacity::new(&config));
            let publish = {
                let stopped = routes.swap_stopped.lock().expect("swap stop mutex");
                if !*stopped
                    && !request.reply.is_closed()
                    && routes.gpus.window_allowed(&self.plan)
                    && routes.single_model(&request.model)
                    && if let Some(card) = &single {
                        (routes.windows.waiters() == 1 || card.blocked)
                            && routes.accepts_single(&request.model, request.requested)
                            && capacity.of(&request.model).1.effective(None) == SMALL
                    } else {
                        capacity.of(&request.model).1.effective(None)
                            == routes
                                .capacity()
                                .of(&request.model)
                                .1
                                .effective(request.requested)
                    }
                {
                    let pressure = single.as_ref().and_then(SingleCard::pressure);
                    *routes.current.lock().expect("engine routes mutex") = Some(Generation {
                        profile: if single.is_some() {
                            Profile::SingleCard
                        } else {
                            Profile::Copies
                        },
                        capacity,
                        inference: config
                            .managed_inference
                            .take()
                            .expect("single managed inference"),
                        activity: Arc::new(GenerationActivity {
                            peers: single.map(|card| plan.peer_check(card)),
                            ..Default::default()
                        }),
                    });
                    routes.gpus.single_started(pressure);
                    true
                } else {
                    false
                }
            };
            if publish {
                routes.generations.send_modify(|count| *count += 1);
                routes.deliver(request);
                return Ok(SwapEnd::WindowChanged);
            }
            if let Err(error) = self
                .process
                .as_mut()
                .expect("single worker")
                .force_stop()
                .await
            {
                routes.revoke();
                return Err(error);
            }
            self.process = None;
        }
        let end = self.restore_window(paths, false).await?;
        if !matches!(end, SwapEnd::Stopped)
            && routes.gpus.window_allowed(&self.plan)
            && !routes.swap_stop_requested()
        {
            routes.deliver(request);
        } else if !matches!(end, SwapEnd::Stopped) {
            routes.windows.put_back(Some(request));
        }
        Ok(end)
    }
}
