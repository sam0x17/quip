//! One owner per independent router. No process handle passes through
//! the request queue. Abandoning a request cannot abort replacement.
use super::*;
use crate::{
    capacity::elastic::{KvCache, ROOT_WINDOW, Role},
    engine::{llama::LlamaEngine, pool::Ledger},
};
use quip_tools::native::Cancellation;
use std::{sync::atomic::AtomicBool, time::Duration};
use tokio::{task::JoinHandle, time::sleep};

const POLL: Duration = Duration::from_millis(100);
const RETRY: Duration = Duration::from_secs(1);

pub(in crate::engine) struct Selection<'a> {
    pub host: &'a CapacityProfile,
    pub candidate: &'a Candidate,
    pub pins: &'a CapacityPins,
    pub cap: Option<u64>,
    pub choice: &'a GpuChoice,
    pub digests: &'a [String],
    pub output: u32,
}

type Approval = Arc<dyn Fn() -> bool + Send + Sync>;

pub(in crate::engine) struct Managed {
    pub group: Arc<Group>,
    stop: Cancellation,
    owners: Vec<JoinHandle<()>>,
}

impl Drop for Managed {
    fn drop(&mut self) {
        self.group.slots.close();
        self.stop.cancel();
    }
}

impl Managed {
    // Install the measured layout with its ledgers closed. The first
    // reservation must wait for a checked worker on the selected card.
    pub(in crate::engine) fn start<F, Fut>(
        plan: Selection<'_>,
        approved: Approval,
        launch: F,
    ) -> Result<Self, String>
    where
        F: Fn(usize) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<LlamaEngine, String>> + Send,
    {
        let Selection {
            host,
            candidate,
            pins,
            cap,
            choice,
            digests,
            output,
        } = plan;
        let devices = candidate.gpu_groups();
        let copies = &candidate.plan().copies;
        let count = devices.len();
        if count == 0
            || count != copies.len()
            || count != digests.len()
            || count != candidate.evaluation().domains().count()
            || digests.iter().any(String::is_empty)
            || output == 0
            || u64::from(output) >= ROOT_WINDOW
            || !approved()
        {
            return Err("Invalid independent worker selection.".into());
        }
        let mut workers = Vec::with_capacity(count);
        for ((ids, copy), domain) in devices
            .iter()
            .zip(copies)
            .zip(candidate.evaluation().domains())
        {
            if ids.len() != 1
                || copy.sequences != 1
                || copy.staged_sequences != 1
                || copy.role != Role::Any
                || copy.kv_cache != KvCache::F16
                || !matches!(domain, Plan::Llama {devices,sequences:1,layout:Layout::Fixed,host_cache:false} if devices.as_slice()==[ROOT_WINDOW])
            {
                return Err("Expected interchangeable independent workers.".into());
            }
            workers.push(Worker {
                devices: ids.clone(),
                ledger: Ledger::new(domain.clone()).map_err(|_| "Invalid standby capacity.")?,
            });
        }
        let slots = Workers::bind(host, candidate, pins, cap, choice, workers)
            .map_err(|_| "The worker selection is no longer eligible.")?;
        slots.standby();
        let group = Arc::new(Group {
            slots,
            devices: devices.to_vec(),
            endpoints: Mutex::new((0..count).map(|_| None).collect()),
        });
        let stop = Cancellation::default();
        let policy = Policy {
            stop: stop.clone(),
            approved,
            output,
            model: host.model.clone(),
        };
        let launch = Arc::new(launch);
        let owners = digests
            .iter()
            .enumerate()
            .map(|(index, key)| {
                let owner = Owner {
                    group: group.clone(),
                    policy: policy.clone(),
                    index,
                    key: key.clone(),
                };
                let launch = launch.clone();
                tokio::spawn(async move { owner.run(|| launch(index)).await })
            })
            .collect();
        Ok(Self {
            group,
            stop,
            owners,
        })
    }

    pub(in crate::engine) async fn shutdown(mut self) {
        self.group.slots.close();
        self.stop.cancel();
        for handle in self.owners.drain(..) {
            handle.await.expect("worker supervisor");
        }
    }
}

#[derive(Clone)]
struct Policy {
    stop: Cancellation,
    approved: Approval,
    output: u32,
    model: String,
}

impl Policy {
    fn current(&self) -> bool {
        !self.stop.is_cancelled() && (self.approved)()
    }

    fn endpoint(&self, engine: &LlamaEngine, key: &str) -> Result<Endpoint, String> {
        if engine.gates.len() != 1
            || engine.primary_digest != key
            || engine.model_id != self.model
            || engine.gate.loader.fixed_count() != Some(1)
            || u64::from(engine.gate.loader.context_tokens) != ROOT_WINDOW
            || !self.current()
        {
            return Err("The staged worker no longer matches its selection.".into());
        }
        let pool = FixedPool::new(&engine.gate).ok_or("Expected a fixed worker.")?;
        let policy = self.clone();
        pool.recover_on_failure(Arc::new(AtomicBool::new(false)));
        pool.require_approval(move || policy.current());
        // Each process serves just this model. Do not make different
        // copies evict each other through the singleton residency lock.
        Endpoint::new(
            pool,
            Residency::new(Arc::new(crate::engine::residency::NoUnload), None),
            self.output,
        )
    }
}

// Stopping is safe only after new leases are fenced and existing
// answers finish. Drains have no caller but retain their lease until
// exit or the orphan deadline. Never signal a reaped process group.
async fn retire(engine: &mut LlamaEngine) {
    engine.close_gates();
    loop {
        if engine.gates.values().all(|gate| {
            // A cancelled stream retains its dispatch lease until
            // this very exit. On a one-slot member a draining row
            // occupies the only slot. No other answer can be live.
            // Wait out additional control or count leases.
            let leases = gate.activity.leases();
            leases == 0
                || (leases == 1
                    && gate.slots.current().as_ref().is_some_and(|binding| {
                        binding.identity.count == 1 && binding.ledger.activity().draining == 1
                    }))
        }) && engine.stop_owned().await.is_ok()
            && engine.gate.slots.exited.is_cancelled()
            && engine
                .gates
                .values()
                .all(|gate| gate.activity.leases() == 0)
        {
            return;
        }
        sleep(POLL).await;
    }
}

struct Owner {
    group: Arc<Group>,
    policy: Policy,
    index: usize,
    key: String,
}

impl Owner {
    async fn run<Fut: Future<Output = Result<LlamaEngine, String>>>(
        &self,
        launch: impl Fn() -> Fut,
    ) {
        let slots = &self.group.slots;
        let mut prior = None;
        let mut delay = RETRY;
        while self.policy.current() {
            if !slots.claim_load(self.index) {
                tokio::select! {
                    () = self.policy.stop.cancelled() => break,
                    () = sleep(POLL) => continue,
                }
            }
            // Never abort the launch future. If approval changed or
            // demand disappeared, reap the new process before reuse.
            if let Ok(mut engine) = launch().await {
                let result = self.attach(&engine, prior.as_ref()).await;
                slots.member_ready(self.index, false);
                if result.is_ok() {
                    let pool = FixedPool::new(&engine.gate).expect("checked router");
                    self.monitor(&mut engine, &pool).await;
                    retire(&mut engine).await;
                    prior = Some(pool);
                    delay = RETRY;
                    slots.member_ready(self.index, true);
                    continue;
                }
                retire(&mut engine).await;
            }
            // A failed start must not prevent another card taking work
            // while this one cools down.
            slots.member_ready(self.index, false);
            tokio::select! {
                () = self.policy.stop.cancelled() => break,
                () = sleep(delay) => {}
            }
            delay = (delay * 2).min(Duration::from_secs(30));
            slots.member_ready(self.index, true);
        }
        slots.close();
        self.policy.stop.cancel();
    }

    async fn attach(&self, engine: &LlamaEngine, prior: Option<&FixedPool>) -> Result<(), String> {
        let endpoint = self.policy.endpoint(engine, &self.key)?;
        engine
            .gate
            .loader
            .independent_gpu
            .set(self.group.devices[self.index][0].clone())
            .map_err(|_| "Router already assigned.")?;
        if self.group.queued() == 0 {
            return Err("No waiting requests.".into());
        }
        tokio::select! {
            () = self.policy.stop.cancelled() => Err("Group stopped.".to_owned()),
            () = async {
                loop {
                    sleep(POLL).await;
                    if !self.policy.current() || self.group.queued()==0 || engine.gpu_wait().is_some() {
                        break;
                    }
                }
            } => Err("Worker no longer needed or GPU unavailable.".to_owned()),
            result = self.group.attach(self.index, prior, endpoint, || self.policy.current()) => result,
        }
    }

    async fn monitor(&self, engine: &mut LlamaEngine, pool: &FixedPool) {
        while self.policy.current()
            && !pool.0.slots.closed()
            && matches!(engine.running(), Ok(true))
            && pool
                .0
                .slots
                .current()
                .as_ref()
                .is_some_and(|binding| binding.ledger.admission_status().0)
        {
            tokio::select! {
                () = pool.0.slots.closing.cancelled() => break,
                () = self.policy.stop.cancelled() => break,
                () = sleep(POLL) => {}
            }
        }
        if !self.policy.current() {
            self.group.slots.close();
            self.policy.stop.cancel();
        }
    }
}
