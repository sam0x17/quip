//! A split waiting for another program may have enough room for a
//! smaller chat on one card. Only unsent work can change assignments.
use super::*;
use crate::engine::linux_managed::single::SplitPressure;

pub(in crate::engine::controller) struct Observation {
    activity: Arc<GenerationActivity>,
    profile: Profile,
    revision: u64,
    pressure: Option<SplitPressure>,
}

impl GpuSwitch {
    pub(in crate::engine::controller) fn sharing(&self) -> bool {
        self.state().pressure.is_some()
    }

    pub(in crate::engine::controller) fn release_split(&self) {
        self.state().resume_split();
        self.wake();
    }

    pub(in crate::engine::controller) fn single_started(&self, pressure: Option<SplitPressure>) {
        let mut state = self.state();
        if pressure.is_none() {
            state.resume_split();
        }
        state.pressure = pressure;
        drop(state);
        self.wake();
    }
}

impl EngineRoutes {
    // Only read the other GPUs when an arrival would otherwise drain a
    // usable worker. Once blocked, the regular watcher handles recovery.
    pub(in crate::engine::controller) fn recheck_split(
        &self,
        model: &str,
        requested: Option<u64>,
        competing: bool,
        checked: Option<Observation>,
    ) -> Option<impl Future<Output = Observation> + use<>> {
        if !self.small_worker()
            || self.gpus.sharing()
            || requested == Some(FULL_CONTEXT_TOKENS)
            || !self.single_model(model)
            || !self.inventory().added.is_empty()
            || (!competing && self.accepts_single(model, requested))
        {
            return None;
        }
        let current = self.current.lock().expect("engine routes mutex");
        let generation = current
            .as_ref()
            .filter(|g| g.profile == Profile::SingleCard)?;
        let mut state = self.gpus.state();
        if state.ready().is_some() || state.tightened() {
            return None;
        }
        let revision = state.revision;
        if let Some(read) = checked
            && read.revision == revision
            && Arc::ptr_eq(&read.activity, &generation.activity)
        {
            // Unlike a blocked split, this worker is still usable. Leave
            // its unsent assignments and their dispatch ranks alone.
            if let Some(pressure) = read.pressure {
                state.pressure = Some(pressure);
                drop(state);
                drop(current);
                self.gpus.wake();
            }
            return None;
        }
        let activity = generation.activity.clone();
        activity.peers.as_ref()?;
        Some(async move {
            let pressure = activity
                .peers
                .as_ref()
                .expect("checked peers")
                .pressure()
                .await;
            Observation {
                activity,
                profile: Profile::SingleCard,
                revision,
                pressure,
            }
        })
    }

    pub(super) fn observe_pressure(&self, waiting: bool) {
        let current = self.current.lock().expect("engine routes mutex");
        let Some(generation) = current.as_ref() else {
            return;
        };
        generation
            .activity
            .gpu_wait
            .store(waiting, Ordering::Release);
        if waiting && matches!(generation.profile, Profile::SingleCard | Profile::Copies) {
            // The device used by a previously idle worker is now busy.
            drop(current);
            self.retire_single(true);
        }
    }

    // The admission check still verifies the model, measurements, free
    // memory and current limits again before replacing the cold router.
    fn can_recall(&self) -> bool {
        !self.dispatch_closed()
            && !self.gpus.pending()
            && !self.gpus.tightened()
            && self.inventory().added.is_empty()
            && !self.has_orphaned_rows()
            && !self.retiring_fixed()
            && !self.placement_deferred()
    }

    pub(super) fn check_pressure(
        &self,
        plan: Arc<EnginePlan>,
    ) -> Option<tokio::task::JoinHandle<Observation>> {
        let (activity, profile) = {
            let current = self.current.lock().expect("engine routes mutex");
            let generation = current.as_ref()?;
            (generation.activity.clone(), generation.profile)
        };
        if profile == Profile::Draining {
            return None;
        }
        let (revision, pressure, ordinary) = {
            let state = self.gpus.state();
            if state.pressure.is_some() {
                (state.revision, state.pressure.clone(), None)
            } else {
                let ordinary = state.ordinary.as_ref()?;
                if profile != Profile::Ordinary
                    || ordinary.used.len() < 2
                    || !activity.gpu_wait.load(Ordering::Acquire)
                    || Arc::strong_count(&activity.small) <= 1
                {
                    return None;
                }
                (state.revision, None, Some(ordinary.clone()))
            }
        };
        if ordinary.is_some() && !self.can_recall() {
            return None;
        }
        if pressure.is_some() && self.local_activity() == (0, 0) && self.windows.waiters() == 0 {
            return None;
        }
        Some(tokio::spawn(async move {
            let EnginePlan::Llama(plan) = plan.as_ref() else {
                unreachable!()
            };
            let pressure = if let Some(ordinary) = ordinary {
                plan.single_card(&ordinary)
                    .await
                    .and_then(|card| card.pressure())
            } else {
                let pressure = pressure.expect("checking a constrained worker");
                plan.split_blocked(&pressure).await.then_some(pressure)
            };
            Observation {
                activity,
                profile,
                revision,
                pressure,
            }
        }))
    }

    pub(super) fn apply_pressure(&self, observation: Observation) {
        // Route selection holds this lock through creation of its dispatch
        // order. Do not snapshot the cutoff midway through an assignment.
        // The watcher can take a fresh reading on the next tick.
        let Ok(_transition) = self.transition.try_lock() else {
            return;
        };
        let Observation {
            activity,
            profile,
            revision,
            pressure,
        } = observation;
        let recall = pressure.is_some() && profile == Profile::Ordinary;
        if recall
            && (!self.can_recall()
                || !activity.gpu_wait.load(Ordering::Acquire)
                || Arc::strong_count(&activity.small) <= 1)
        {
            return;
        }
        let current = self.current.lock().expect("engine routes mutex");
        let Some(generation) = current
            .as_ref()
            .filter(|g| g.profile == profile && Arc::ptr_eq(&activity, &g.activity))
        else {
            return;
        };
        let mut state = self.gpus.state();
        if state.revision != revision || state.pressure.is_some() == pressure.is_some() {
            return;
        }
        let restore = if let Some(pressure) = pressure {
            state.pressure = Some(pressure);
            state.redirect_through = state.serial;
            false
        } else {
            let (active, queued) = generation.inference.activity();
            let restore =
                profile == Profile::SingleCard && (active + queued > 1 || !state.parked.is_empty());
            state.resume_split();
            restore
        };
        drop(state);
        drop(current);
        if restore {
            self.restore_single();
        }
        self.gpus.wake();
    }

    pub(in crate::engine::controller) fn park_split(
        &self,
        owner: Owner,
        model: &str,
        requested: Option<u64>,
    ) -> Option<Arc<Ticket>> {
        if !self.gpus.sharing()
            || requested == Some(FULL_CONTEXT_TOKENS)
            || self.accepts_single(model, requested)
            || !self.single_model(model)
            || self.gpus.pending()
            || self.gpus.tightened()
            || !self.inventory().added.is_empty()
        {
            return None;
        }
        let ticket = self
            .gpus
            .ticket(owner)
            .or_else(|| Some(self.gpus.order(owner)?.preserve()))?;
        let mut state = self.gpus.state();
        if state.pressure.is_none() || ticket.serial <= state.revoked_through {
            return None;
        }
        state.parked.insert(ticket.serial);
        drop(state);
        self.gpus.wake();
        Some(ticket)
    }

    pub(in crate::engine::controller) fn draining_split(&self) -> bool {
        self.gpus.sharing() && !self.small_worker() && self.local_activity() != (0, 0)
    }
}

#[cfg(test)]
impl GpuWatch {
    pub(in crate::engine) async fn finish_read_during_assignment(&mut self) {
        let routes = self.routes.clone();
        let _assignment = routes.transition.lock().await;
        assert!(self.pressure.is_some());
        self.changed().await;
        assert!(!routes.gpus.sharing());
    }
}
