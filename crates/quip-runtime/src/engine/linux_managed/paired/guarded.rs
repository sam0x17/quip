//! Replay an isolated, measured pair under one lease. The two launch
//! owners retain both leases through their final process exits. A stale
//! route or a dropped shutdown future cannot extend or shorten ownership.
use super::*;
use crate::capacity::elastic::evaluate;
use llama::{Group, GroupLease, LaunchFailure, ManagedWorkers, RouterKind};
use quip_agent::executor::{InferenceGate, PoolAdmission, RouteTurn};
use quip_models::{ErrorKind, ModelError, OpenAiProvider};
use quip_types::SessionId;
use std::{
    pin::Pin,
    sync::{
        OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::task::spawn_blocking;

struct Review {
    study: Study,
    lease: GroupLease,
    fit: [GpuMemory; 2],
    kind: RouterKind,
    group: OnceLock<Weak<Group>>,
    valid: AtomicBool,
}

pub(in crate::engine) struct Team {
    managed: ManagedWorkers,
    review: Weak<Review>,
}

impl Study {
    pub(in crate::engine) async fn launch(
        self,
        fit: [GpuMemory; 2],
        data: Measurements,
        demand: RootDemand,
        kind: RouterKind,
    ) -> RuntimeResult<Team> {
        let directory = self.plan.state_dir.join("managed-llama");
        Directory::create(&directory).map_err(state_error)?;
        let lease = GroupLease::acquire(&directory).await.map_err(state_error)?;
        // Select under the very lease the child routers will inherit.
        // Return owned evidence, never a reference into the blocking job.
        let review = Arc::new(Review {
            study: self,
            lease,
            fit,
            kind,
            group: OnceLock::new(),
            valid: AtomicBool::new(true),
        });
        let snapshot = review.clone();
        let (candidate, cap) = spawn_blocking(move || -> RuntimeResult<_> {
            let (_, checked) = snapshot
                .study
                .evaluate(snapshot.fit.clone(), &data, demand)?;
            snapshot.check_lease()?;
            Ok((checked.candidate, checked.cap))
        })
        .await
        .map_err(state_error)??;
        let checked = Checked {
            study: &review.study,
            candidate,
            cap,
        };
        let current = Arc::downgrade(&review);
        let owned = review.clone();
        let managed = ManagedWorkers::start(
            checked.selection(),
            Arc::new(move || {
                current
                    .upgrade()
                    .is_some_and(|r| r.valid.load(Ordering::Acquire))
            }),
            move |index| owned.clone().start(index),
        )
        .map_err(state_error)?;
        review
            .group
            .set(Arc::downgrade(&managed.group))
            .expect("one group per launch");
        Ok(Team {
            managed,
            review: Arc::downgrade(&review),
        })
    }
}

impl Review {
    fn check_lease(&self) -> RuntimeResult<()> {
        self.lease
            .check(&self.study.plan.state_dir.join("managed-llama"))
            .map_err(state_error)
    }

    fn revoke(&self) {
        if self.valid.swap(false, Ordering::AcqRel)
            && let Some(group) = self.group.get().and_then(Weak::upgrade)
        {
            group.close();
        }
    }

    fn current(&self) -> RuntimeResult<Arc<DetectedGpus>> {
        let result = self.study.reviewed().and_then(|(fresh, _)| {
            self.check_lease()?;
            if !self.valid.load(Ordering::Acquire) {
                return Err(state_error("Independent workers retired."));
            }
            Ok(fresh)
        });
        if result.is_err() {
            self.revoke();
        }
        result
    }

    // A stale selection fences both owners. A transient foreign job,
    // missing free bytes or a failed launch quarantines only this card.
    fn prepare(&self, index: usize) -> RuntimeResult<LlamaConfig> {
        let fresh = self.current()?;
        let study = &self.study;
        let mut gpu = self.fit[index].clone();
        let free = study.plan.inventory.free_memory()?;
        let apps = study.plan.inventory.compute_apps()?;
        // The peer may be live. Never infer ownership of its processes
        // or subtract their memory from the target's own free reading.
        let peer = &self.fit[1 - index].device_uuid;
        if apps
            .iter()
            .any(|app| !app.gpu_uuid.eq_ignore_ascii_case(peer))
        {
            return Err(state_error("The target GPU is busy or its use is unknown."));
        }
        let (config, bytes) = study.member(&fresh, index, &free)?;
        gpu.available = bytes;
        gpu.held = Some(0);
        let copy = study.layout.copies[index].clone();
        let shape =
            LinuxLayout::new(copy.sequences, copy.layout, copy.kv_cache).map_err(state_error)?;
        let card = &config
            .gpu_reading
            .as_ref()
            .expect("restricted reading")
            .selection
            .launched()[0]
            .device;
        if let Some(limit) = fresh.choice.limit_mib(&card.uuid, card.memory_total_mib) {
            gpu = gpu.with_limit(shape, limit * MIB, 0);
        }
        let layout = CapacityPlan {
            copies: vec![copy],
            sub_agents: None,
        };
        if evaluate(&layout, &MemoryBudget::Gpu(gpu))
            .map_err(state_error)?
            .window_each
            != ROOT_WINDOW
        {
            return Err(state_error("The measured worker no longer fits."));
        }
        // Free-memory and process queries may have taken a long time.
        self.current()?;
        Directory::create(&config.working_directory).map_err(state_error)?;
        Ok(config)
    }

    async fn start(self: Arc<Self>, index: usize) -> Result<LlamaEngine, LaunchFailure> {
        let review = self.clone();
        let config = match spawn_blocking(move || review.prepare(index)).await {
            Ok(Ok(config)) => config,
            Ok(Err(_)) => return Err(LlamaError::GpuUnavailable.into()),
            Err(_) => {
                self.revoke();
                return Err(LlamaError::GpuUnavailable.into());
            }
        };
        // No cancellation or error mapping after the launch. Even if
        // eligibility changed, the owner gets the complete child handle.
        let result = self
            .lease
            .launch_member(config, &self.fit[index].device_uuid, &self.kind)
            .await;
        // Revocation prevents attachment without losing the child.
        if result.is_ok() && recheck(&Arc::downgrade(&self)).await.is_err() {
            self.revoke();
        }
        result
    }
}

// Never hold a queue lock, a synchronous approval callback or a reactor
// thread while re-reading files, driver data and health.
async fn recheck(weak: &Weak<Review>) -> Result<(), String> {
    let review = weak.upgrade().ok_or("Independent workers retired.")?;
    let snapshot = review.clone();
    match spawn_blocking(move || snapshot.current()).await {
        Ok(result) => result.map(|_| ()).map_err(|e| e.to_string()),
        Err(error) => {
            review.revoke();
            Err(error.to_string())
        }
    }
}

impl Team {
    pub(in crate::engine) async fn assign(
        &self,
        session: SessionId,
        private: bool,
        turn: RouteTurn,
        window: u64,
    ) -> Result<(OpenAiProvider, Arc<dyn InferenceGate>), String> {
        let group = &self.managed.group;
        let mut pending = group.register(session, private, turn, window)?;
        let (provider, route) =
            group
                .assign_registered(&mut pending)
                .await
                .map_err(|e| match e {
                    llama::DispatchError::Replaced => "The workers were replaced.".to_owned(),
                    llama::DispatchError::Blocked(reason) => reason,
                })?;
        recheck(&self.review).await?;
        let provider = if private {
            provider.without_cache_store()
        } else {
            provider
        };
        let gate = Arc::new(Gate {
            route,
            review: self.review.clone(),
            admitted: AtomicBool::new(false),
        });
        let current = Arc::downgrade(&gate);
        let provider = provider.with_llama_dispatch_guard(
            move || {
                if current
                    .upgrade()
                    .is_some_and(|gate| gate.admitted.load(Ordering::Acquire))
                {
                    Ok(())
                } else {
                    Err(ModelError::new(
                        ErrorKind::Cancelled,
                        "The worker has no reviewed grant.",
                    ))
                }
            },
            std::future::pending,
        );
        Ok((provider, gate))
    }

    pub(in crate::engine) fn revoke(&self) {
        if let Some(review) = self.review.upgrade() {
            review.valid.store(false, Ordering::Release);
        }
        self.managed.revoke();
    }

    pub(in crate::engine) async fn shutdown(&self) {
        self.revoke();
        self.managed.shutdown().await;
    }
}

struct Gate {
    route: Arc<dyn InferenceGate>,
    review: Weak<Review>,
    admitted: AtomicBool,
}

impl InferenceGate for Gate {
    fn needs_fresh_assignment(&self) -> bool {
        true
    }
    fn acquire(&self) -> Result<Box<dyn Send>, String> {
        self.route.acquire()
    }
    fn pool(&self) -> Option<&dyn PoolAdmission> {
        self.route.pool()
    }
    fn check_dispatch(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            self.route.check_dispatch().await?;
            recheck(&self.review).await?;
            // Only the caller finishing the admission can allow sends.
            // A detached blocking read cannot open a cancelled grant.
            self.admitted.store(true, Ordering::Release);
            Ok(())
        })
    }
    fn reassign_before_send(&self) -> Option<Box<dyn Send>> {
        self.route.reassign_before_send()
    }
    fn reassign_refused(&self) -> Option<Box<dyn Send>> {
        self.route.reassign_refused()
    }
}
