//! A cache can shrink without losing a slot. Only schedule a reload if
//! the model is cold and a fresh reading can fit a larger shared pool.
use super::*;

impl EngineRoutes {
    fn idle_worker(&self) -> Option<Arc<GenerationActivity>> {
        if self.dispatch_closed() || self.windows.waiters() != 0 || self.has_orphaned_rows() {
            return None;
        }
        let current = self.current.lock().expect("engine routes mutex");
        let worker = current.as_ref()?;
        if worker.profile != Profile::Ordinary
            || worker.inference.resident().is_some()
            || worker.inference.activity() != (0, 0)
            || worker.inference.retiring_fixed()
        {
            return None;
        }
        let runs = worker.activity.runs.lock().expect("engine activity mutex");
        (runs.by_run.is_empty() && runs.pooled.is_empty()).then(|| worker.activity.clone())
    }

    // A busy stop or a delayed inventory retry can leave the first
    // observation stale. The transition owner rechecks before withdrawal.
    pub(in crate::engine::controller) async fn confirm_growth(
        &self,
        plan: Arc<EnginePlan>,
        devices: &LaunchedGpus,
    ) -> bool {
        if !devices.expanding_cache() {
            return true;
        }
        let devices = devices.clone();
        let fits = self.idle_worker().is_some()
            && tokio::task::spawn_blocking(move || {
                matches!(plan.as_ref(), EnginePlan::Llama(plan) if devices.can_expand_cache(plan) && devices.choice == plan.saved_choice())
            }).await.unwrap_or(false)
            && self.idle_worker().is_some();
        if !fits {
            if let Some(devices) = self.gpus.state().ordinary.as_mut() {
                devices.cache_checked(false);
            }
            self.gpus.wake();
        }
        fits
    }
}

impl GpuWatch {
    pub(super) fn check_growth(&mut self) {
        let devices = {
            let state = self.routes.gpus.state();
            let Some(devices) = state.ordinary.as_ref() else {
                return;
            };
            if state.pending.is_some()
                || state.saved.as_ref() != Some(&devices.choice)
                || !devices.cache_check_due(Instant::now())
            {
                return;
            }
            self.revision = state.revision;
            devices.clone()
        };
        let Some(activity) = self.routes.idle_worker() else {
            return;
        };
        let plan = self.plan.clone();
        self.growth = Some(tokio::task::spawn_blocking(move || {
            let fits =
                matches!(plan.as_ref(), EnginePlan::Llama(plan) if devices.can_expand_cache(plan));
            (activity, fits)
        }));
    }

    pub(super) fn finish_growth(&self, result: Option<(Arc<GenerationActivity>, bool)>) {
        // A route, saved edit or replacement could have arrived during
        // the driver read. A failed observation leaves the worker intact.
        let routes = &self.routes;
        let Ok(_transition) = routes.transition.try_lock() else {
            return;
        };
        let fits = result.is_some_and(|(old, fits)| {
            fits && routes
                .idle_worker()
                .is_some_and(|current| Arc::ptr_eq(&current, &old))
        });
        let mut state = routes.gpus.state();
        if state.revision != self.revision || state.pending.is_some() {
            return;
        }
        if let Some(devices) = state.ordinary.as_mut() {
            let EnginePlan::Llama(plan) = self.plan.as_ref() else {
                return;
            };
            let ready = fits && devices.choice == plan.saved_choice();
            devices.cache_checked(ready);
            if ready {
                routes.wanted.notify_one();
            }
        }
    }

    #[cfg(test)]
    pub(in crate::engine) async fn start_growth_check(&mut self) {
        self.routes
            .gpus
            .state()
            .ordinary
            .as_mut()
            .unwrap()
            .expire_cache_check();
        self.tick.reset_immediately();
        self.changed().await;
    }

    #[cfg(test)]
    pub(in crate::engine) async fn check_growth_now(&mut self) {
        self.start_growth_check().await;
        if self.growth.is_some() {
            self.changed().await;
        }
    }
}
