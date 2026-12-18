//! A lone, explicitly small chat can leave the other cards free. The
//! ordinary catalog remains installed throughout. Small requests can
//! share the healthy device when the split would wait on another GPU.
use super::*;
use crate::engine::linux_managed::single::SingleFailure;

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
            .filter(|g| g.profile == Profile::SingleCard)
        {
            generation.profile = Profile::Draining;
            self.windows.reselect.store(pressure, Ordering::Release);
            // Only admission futures poll this signal. A stream that
            // already dispatched retains its lease until it finishes.
            generation.activity.retiring.cancel();
            self.wanted.notify_one();
        }
    }

    fn accepts_single(&self, model: &str, requested: Option<u64>) -> bool {
        let catalog = self.capacity();
        requested.is_some_and(|n| (1..=SMALL).contains(&n))
            && (model.is_empty() || catalog.serves(model) && catalog.is_configured(model))
            && !self.removals.withdrawn(model)
            && self.health_cap(&catalog, model).is_none()
    }

    pub(in crate::engine::controller) fn sharing_card(&self) -> Option<Arc<GenerationActivity>> {
        let current = self.current.lock().expect("engine routes mutex");
        let g = current.as_ref()?;
        (g.profile == Profile::SingleCard
            && g.activity
                .pressure
                .lock()
                .expect("split pressure")
                .is_some())
        .then(|| g.activity.clone())
    }

    // Check while holding the transition and the head ticket. An
    // incompatible window must never be clamped to a smaller worker.
    pub(in crate::engine::controller) fn check_single_demand(
        &self,
        model: &str,
        requested: Option<u64>,
    ) {
        if self.small_worker()
            && (!self.accepts_single(model, requested)
                || (self.sharing_card().is_none()
                    && (self.local_activity() != (0, 0) || self.windows.waiters() > 1))
                || self.gpus.pending()
                || self.gpus.tightened()
                || !self.inventory().added.is_empty())
        {
            self.restore_single();
        }
    }

    pub(in crate::engine::controller) fn small_request(
        &self,
        model: &str,
        requested: Option<u64>,
    ) -> Option<u64> {
        let requested = requested?;
        if requested > SMALL
            || self.small_worker()
            || self.temporary_window()
            || self.gpus.pending()
            || self.gpus.tightened()
            || self.dispatch_closed()
            || self
                .windows
                .backoff
                .lock()
                .expect("placement backoff")
                .is_some_and(|until| Instant::now() < until)
            || !self.inventory().added.is_empty()
            || self.local_activity() != (0, 0)
            || self.has_orphaned_rows()
            || self.retiring_fixed()
            || self.resident().is_some()
            || !self.accepts_single(model, Some(requested))
        {
            return None;
        }
        let launch = self.gpus.ordinary()?;
        (launch.used.len() > 1 && launch.limit? >= SMALL).then_some(requested)
    }

    fn deliver(&self, request: Request) {
        if request.reply.is_closed() {
            return;
        }
        let route = self.route_current(
            request.session,
            request.run,
            request.private,
            &request.model,
            request.small,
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
                && routes
                    .small_request(&request.model, request.small)
                    .is_some()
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
            if routes.swap_stop_requested()
                || !routes.gpus.window_allowed(&self.plan)
                || routes.gpus.ahead((request.session, request.run))
            {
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
            plan.single_card(paths, &ordinary).await
        } else {
            None
        };
        let ready = if let Some(card) = selected
            && (routes.windows.waiters() == 1 || card.pressure.is_some())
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
                || (routes.windows.waiters() != 1 && card.pressure.is_none())
                || !routes.gpus.window_allowed(&self.plan)
            {
                break None;
            }
            match plan.launch_single(paths, &card).await {
                Ok(pair) => break Some(pair),
                Err(SingleFailure::Pressure) if !retried => {
                    let Some(ordinary) = routes.gpus.ordinary() else {
                        break None;
                    };
                    let Some(next) = plan.single_card(paths, &ordinary).await else {
                        break None;
                    };
                    if card.card == next.card {
                        break None;
                    }
                    retried = true;
                    card = next;
                }
                Err(SingleFailure::Unavailable | SingleFailure::Pressure) => break None,
                Err(SingleFailure::Cleanup(error)) => {
                    routes.revoke();
                    return Err(error);
                }
            }
        };
        if let Some((mut config, engine)) = launch {
            self.process = Some(ManagedEngine::Llama(Box::new(engine)));
            let capacity = Arc::new(GenerationCapacity::new(&config));
            let publish = {
                let stopped = routes.swap_stopped.lock().expect("swap stop mutex");
                if !*stopped
                    && !request.reply.is_closed()
                    && routes.gpus.window_allowed(&self.plan)
                    && (routes.windows.waiters() == 1 || card.pressure.is_some())
                    && routes.accepts_single(&request.model, request.small)
                    && capacity.of(&request.model).1.effective(None) == SMALL
                {
                    *routes.current.lock().expect("engine routes mutex") = Some(Generation {
                        profile: Profile::SingleCard,
                        capacity,
                        inference: config
                            .managed_inference
                            .take()
                            .expect("single managed inference"),
                        activity: Arc::new(GenerationActivity {
                            pressure: Mutex::new(card.pressure),
                            ..Default::default()
                        }),
                    });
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
