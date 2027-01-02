use super::{
    ManagedEngine, ManagedLlamaPlan,
    omlx::{ChildLoad, ManagedInference, ManagedOmlxPlan, ManagedRoute},
    residency::SWITCH_MAX_WAIT,
    state_error,
};
use crate::{
    ExecutionConfig, Result, RuntimeError, RuntimePaths,
    capacity::{
        auto_probe::{AutoProbeRecord, read_auto_probe},
        health::{CapacityErrorKind, HealthMonitor},
        probe::ProbeProgress,
        write_applied,
    },
    execution::{GenerationCapacity, protocol},
    settings::filesystem::Directory,
};
use quip_agent::executor::{InferenceGate, InferenceRoute, RouteTurn, Routing, name_route_wait};
use quip_models::{EndpointConfig, ErrorKind, ModelError};
use quip_tools::native::Cancellation;
use quip_types::*;
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{oneshot, watch},
    time::Instant,
};

mod cache;
mod gpu_switch;
#[cfg(test)]
mod independent;
mod probe;
#[cfg(target_os = "linux")]
mod reboot;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod rejoin;
mod removal;
mod window;

#[cfg(test)]
pub(crate) use probe::ProbeScript;
pub(crate) use probe::{PROBE_CANCEL_BOUND, ProbeEnd, ProbeHandle, ProbeStop};

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
pub(super) fn simulate_previous_boot(state: &Path) {
    let directory = Directory::open(state).unwrap().unwrap();
    directory.write(INTENT_FILE, INHIBITED, || Ok(())).unwrap();
    reboot::remember_on(&directory, "6bbde578-6405-40e2-9217-b0b500aef0e3".into());
}

pub(super) const INTENT_FILE: &str = "inference-engine";
pub(super) const INHIBITED: &[u8] = b"inhibited-v1\n";
const ENABLED: &[u8] = b"enabled-v1\n";

/// What `quip engine stop` or `quip engine start` last recorded for the
/// managed engine in `<state>/inference-engine`. The daemon honors it each
/// time it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineIntent {
    /// Nothing is recorded: the engine starts with the daemon.
    Unrecorded,
    /// `enabled-v1`, from `quip engine start`: the engine starts with the
    /// daemon.
    Enabled,
    /// `inhibited-v1`, from `quip engine stop`: the engine stays stopped,
    /// across daemon restarts, until `quip engine start`.
    Inhibited,
}

impl EngineIntent {
    pub fn is_inhibited(self) -> bool {
        self == Self::Inhibited
    }

    /// The recorded value, such as `inhibited-v1`, or `none`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Unrecorded => "none",
            Self::Enabled => "enabled-v1",
            Self::Inhibited => "inhibited-v1",
        }
    }
}

/// The error [`read_engine_intent`] gives for an intent file whose content
/// this build does not know, unlike one it cannot read.
pub const INVALID_ENGINE_INTENT: &str = "invalid managed engine intent";

/// The intent in `directory`, the daemon's private state directory. An
/// unknown value is an error, so a daemon never starts an engine that a
/// later build's intent may have stopped.
fn read_intent(directory: &Directory) -> Result<EngineIntent> {
    match directory
        .read(INTENT_FILE, INHIBITED.len())
        .map_err(state_error)?
        .as_deref()
    {
        Some(INHIBITED) => Ok(EngineIntent::Inhibited),
        Some(ENABLED) => Ok(EngineIntent::Enabled),
        None => Ok(EngineIntent::Unrecorded),
        Some(_) => Err(state_error(INVALID_ENGINE_INTENT)),
    }
}

/// The managed engine's intent in the state directory `state_dir`, read
/// with the parser the daemon uses when it starts, so a client such as
/// `quip doctor` or `quip setup` reports what the daemon does. A state
/// directory that does not exist yet records nothing. An error is the one
/// that stops the daemon's start.
pub fn read_engine_intent(state_dir: &Path) -> Result<EngineIntent> {
    match Directory::open(state_dir).map_err(state_error)? {
        Some(directory) => read_intent(&directory),
        None => Ok(EngineIntent::Unrecorded),
    }
}

pub(crate) struct EngineControl {
    pub request: EngineRequest,
    pub reply: oneshot::Sender<std::result::Result<ServerResult, ProtocolError>>,
}

/// What a client asks of the engine controller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EngineRequest {
    Monitor,
    Engine(EngineCommand),
    Capacity(CapacityCommand),
    Remove {
        model: String,
        action: crate::models::remove::Removal,
    },
}

pub(crate) enum EnginePlan {
    Omlx(ManagedOmlxPlan),
    Llama(ManagedLlamaPlan),
}

impl EnginePlan {
    fn backend(&self) -> EngineBackend {
        match self {
            Self::Omlx(_) => EngineBackend::Omlx,
            Self::Llama(_) => EngineBackend::LlamaCpp,
        }
    }

    /// The `[capacity]` settings the engine launched with.
    pub(crate) fn capacity_settings(&self) -> &crate::settings::CapacitySettings {
        match self {
            Self::Omlx(plan) => plan.capacity_settings(),
            Self::Llama(plan) => plan.capacity_settings(),
        }
    }

    /// Report llama.cpp placements to `health`. oMLX has none to report.
    fn observe_health(&mut self, health: &Arc<HealthMonitor>) {
        if let Self::Llama(plan) = self {
            plan.observe_health(health.clone());
        }
    }

    /// llama.cpp maps Qwen4's per-layer embeddings from the GGUF file.
    /// Cascade has no such table.
    pub(crate) fn memory_mode(&self) -> quip_types::MemoryMode {
        match self {
            Self::Omlx(plan) if plan.ple_ssd_offload() => quip_types::MemoryMode::SsdPle,
            Self::Omlx(_) => quip_types::MemoryMode::Resident,
            Self::Llama(plan)
                if plan.installed().0.family == quip_models::catalog::QWEN4_FAMILY =>
            {
                quip_types::MemoryMode::SsdPle
            }
            Self::Llama(_) => quip_types::MemoryMode::Resident,
        }
    }

    /// The display and tool profile without a backend bound to it. The
    /// managed router is the only path to inference for this profile.
    pub(super) fn unbound_execution(&self) -> Result<ExecutionConfig> {
        let endpoint =
            EndpointConfig::new("http://127.0.0.1:1/v1/chat/completions").map_err(state_error)?;
        match self {
            Self::Omlx(plan) => plan.execution(endpoint),
            Self::Llama(plan) => plan.execution(endpoint),
        }
    }

    /// Preview the verified models for an inventory swap on the ordinary
    /// generation's GPUs, or for a fresh launch when stopped.
    async fn next_execution(
        &self,
        paths: &RuntimePaths,
        ordinary: Option<super::linux_managed::LaunchedGpus>,
    ) -> Result<ExecutionConfig> {
        let endpoint =
            EndpointConfig::new("http://127.0.0.1:1/v1/chat/completions").map_err(state_error)?;
        match self {
            Self::Omlx(plan) => {
                let plan = plan.clone();
                let state = paths.state.clone();
                tokio::task::spawn_blocking(move || plan.next_execution(endpoint, &state))
                    .await
                    .map_err(state_error)?
            }
            Self::Llama(plan) => plan.next_execution(endpoint, &paths.state, ordinary).await,
        }
    }

    /// Why the saved GPU choice, rather than the host, keeps managed
    /// llama.cpp from launching now: none of the GPUs `capacity.gpus` lists
    /// can run the model, while the driver lists others.
    async fn unusable_gpu_choice(&self) -> Option<String> {
        match self {
            Self::Omlx(_) => None,
            Self::Llama(plan) => plan.read_gpus().await.unusable_choice(),
        }
    }

    /// Start a generation with the capacity resolved from the receipts saved
    /// now: its context ceiling, output limit and, when the count is
    /// automatic, the measured instance count. The returned configuration's
    /// `capacity` is that resolution.
    async fn launch(&self, paths: &RuntimePaths) -> Result<(ExecutionConfig, ManagedEngine)> {
        self.launch_serving(paths, None).await
    }

    /// [`Self::launch`], serving of the other installed models only those
    /// `only` names when it names any.
    async fn launch_serving(
        &self,
        paths: &RuntimePaths,
        only: Option<&[String]>,
    ) -> Result<(ExecutionConfig, ManagedEngine)> {
        match self {
            Self::Omlx(plan) => {
                let (config, engine) = plan.start(paths, only).await?;
                Ok((config, ManagedEngine::Omlx(Box::new(engine))))
            }
            Self::Llama(plan) => {
                let (config, engine) = plan.start_serving(paths, only).await?;
                Ok((config, ManagedEngine::Llama(Box::new(engine))))
            }
        }
    }
}

pub(crate) struct EngineRoutes {
    backend: EngineBackend,
    current: Mutex<Option<Generation>>,
    windows: window::Windows,
    gpus: Arc<gpu_switch::GpuSwitch>,
    /// What chats see of the engine's capacity: the current generation's,
    /// or while none is published, the last launched or resolved one.
    capacity: Mutex<Arc<GenerationCapacity>>,
    /// Held by every engine command, and by a capacity probe from its drain
    /// until production is back, so a route request waits instead of
    /// failing.
    transition: Arc<tokio::sync::Mutex<()>>,
    dispatch: Dispatch,
    /// Capacity errors and degraded loads of the configured model since
    /// the generation launched, and the temporary cap they set (design
    /// section 6.6). The other monitors live with their served models.
    health: Arc<HealthMonitor>,
    /// The models installed since the current generation launched, which
    /// the next one serves (design section 7.3).
    inventory: Mutex<Inventory>,
    removals: removal::Removals,
    /// Sent when a generation is published or revoked, so a request for a
    /// model only the next generation serves looks again.
    generations: watch::Sender<u64>,
    /// Woken when a request waits for such a model, or the installed
    /// models are to be read again.
    wanted: Arc<tokio::sync::Notify>,
    /// A client listed the chat models, or a turn's saved default model is
    /// not listed: the installed models are to be read again, as a model
    /// may have been installed outside the daemon since.
    reread: AtomicBool,
    /// An inventory swap runs as the engine's transition.
    swapping: AtomicBool,
    /// A lifecycle stop or restart, `quip engine stop` or the daemon's
    /// shutdown asked the running swap to end early (design section 7.9).
    swap_stopped: Mutex<bool>,
}

/// What the next generation adds to the current one.
struct Inventory {
    /// The capacity the next generation launches with, as it was resolved
    /// when the added models were found.
    next: Option<Arc<GenerationCapacity>>,
    /// The models it adds, as chats list them.
    added: Vec<ChatModel>,
    /// The requests that wait for one of them now. Each holds a
    /// [`Waiter`], which counts it until its wait ends, however it ends.
    waiters: usize,
    /// When the first of the requests waiting now began to wait; `None`
    /// once none waits.
    wanted_since: Option<Instant>,
    /// A swap the engine refused as busy, or whose generation did not
    /// start, is tried again from here.
    retry_at: Option<Instant>,
    /// Why the last swap was deferred, which the daemon's log says once.
    deferred: Option<String>,
    /// A failed launch refuses the added models for its own pause. Later
    /// deferrals of the stop check must not renew that refusal.
    failed: Option<(String, Instant)>,
    /// The swaps in a row whose generation did not start, which double the
    /// pause before the next.
    failures: u32,
    /// How long busy chats may keep the engine from draining once a request
    /// waits, before new requests wait for the swap.
    swap_wait: Duration,
    /// How long the swap waits for the requests in flight.
    drain_wait: Duration,
    /// The pause after the first swap whose generation did not start.
    failure_pause: Duration,
}

impl Inventory {
    fn new() -> Self {
        Self {
            next: None,
            added: Vec::new(),
            waiters: 0,
            wanted_since: None,
            retry_at: None,
            deferred: None,
            failed: None,
            failures: 0,
            swap_wait: SWITCH_MAX_WAIT,
            drain_wait: SWITCH_MAX_WAIT,
            failure_pause: SWAP_FAILED_PAUSE,
        }
    }

    fn launch_failure(&self, now: Instant) -> Option<(&str, Duration)> {
        let (reason, until) = self.failed.as_ref()?;
        (now < *until).then(|| (reason.as_str(), *until - now))
    }

    fn defer(&mut self) {
        let now = Instant::now();
        let retry_at = now + SWAP_RETRY;
        self.retry_at = Some(self.retry_at.map_or(retry_at, |at| at.max(retry_at)));
        if let Some(since) = &mut self.wanted_since {
            *since = now;
        }
    }

    /// Forget the added models. The requests still waiting stay counted:
    /// each looks again and stops waiting.
    fn clear(&mut self) {
        *self = Self {
            waiters: self.waiters,
            wanted_since: self.wanted_since,
            swap_wait: self.swap_wait,
            drain_wait: self.drain_wait,
            failure_pause: self.failure_pause,
            ..Self::new()
        };
    }
}

/// Counts a request that waits for a model only the next generation
/// serves, from its first look until its wait ends: it got a route, or
/// its turn was cancelled and the wait dropped. The last one to leave
/// clears the wait's start, so a swap waits for its drain point again.
struct Waiter<'a>(&'a EngineRoutes);

impl<'a> Waiter<'a> {
    fn enter(routes: &'a EngineRoutes) -> Self {
        let mut inventory = routes.inventory();
        inventory.waiters += 1;
        inventory.wanted_since.get_or_insert_with(Instant::now);
        Self(routes)
    }
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        let mut inventory = self.0.inventory();
        inventory.waiters -= 1;
        if inventory.waiters == 0 {
            inventory.wanted_since = None;
        }
    }
}

/// Where the swap to a generation that serves the models installed since
/// the current one launched stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SwapCheck {
    /// No model waits to be added, or no generation runs.
    None,
    /// The swap waits for its drain point.
    Waiting,
    /// The swap may start: nothing runs on the engine, and either no model
    /// is loaded or a request waits for an added model; or a request has
    /// waited the whole bound, and the swap takes a request boundary.
    Due,
}

/// How a swap to a generation that serves the added models ended.
#[derive(Debug)]
pub(crate) enum SwapEnd {
    /// The new generation serves them.
    Swapped,
    /// A temporary context profile started or the normal one returned.
    WindowChanged,
    /// The saved GPU choice took effect.
    GpusChanged,
    /// Nothing changed: nothing was to be added, the drain point passed
    /// before the swap began, or the requests that waited for the added
    /// models went away while it waited for the others to finish.
    Unchanged,
    /// Nothing changed, as the engine did not drain in time; the swap is
    /// tried again shortly.
    Deferred,
    /// The engine stopped for the swap, and a lifecycle stop, `quip engine
    /// stop` or the daemon's shutdown came before the next generation
    /// launched: the engine stays stopped for it, and starts again with
    /// every installed model if the daemon stays and nothing inhibits it.
    Stopped,
    /// The next generation did not start, and the engine serves the models
    /// it served before again; the swap is tried again after a pause.
    Reverted,
}

/// An engine's gate that also tells the health monitor about capacity
/// errors, with the run whose request met them.
struct HealthGate {
    /// The assignment uses a shared pool or an explicit window above Auto.
    shared_window: bool,
    window: u64,
    gate: Arc<dyn InferenceGate>,
    health: Option<Arc<HealthMonitor>>,
    #[cfg(test)]
    promised: Option<u64>,
    activity: Arc<GenerationActivity>,
    run: Option<RunId>,
    order: Option<gpu_switch::DispatchOrder>,
    redirected: Mutex<Option<Box<dyn Send>>>,
    claim: Arc<removal::Claim>,
}

impl HealthGate {
    // The caller must already have proof of a non-send. The ticket
    // preserves the old assignment order even if the GPU choice and
    // worker count have not changed yet.
    fn retirement_ticket(&self, proof: Box<dyn Send>) -> Box<dyn Send> {
        // Independently assigned workers retain their own family rank
        // in the proof. They must never wait behind a second queue.
        #[cfg(test)]
        if self.promised.is_some() {
            return proof;
        }
        match &self.order {
            Some(order) => Box::new((proof, order.preserve())),
            None => proof,
        }
    }

    fn check_window(&self) -> bool {
        #[cfg(test)]
        if self.promised.is_some() {
            return true;
        }
        self.shared_window
    }

    // The same guard runs on completions and on retained tokenizer
    // handles. A count can observe a change after a sibling has sent.
    // Preserve priority only if the pool fences the unsent preparation.
    fn record_redirect(&self, ticket: Box<dyn Send>) {
        let mut pending = self.redirected.lock().expect("GPU redirect");
        if pending.is_none() && self.gate.pool().is_none_or(|pool| pool.withdraw_unsent()) {
            *pending = Some(ticket);
        }
    }

    fn check_redirect(&self) -> std::result::Result<(), String> {
        if self.check_window()
            && self
                .health
                .as_ref()
                .and_then(|h| h.cap())
                .is_some_and(|cap| cap < self.window)
        {
            #[cfg(test)]
            if self.promised.is_some() {
                return Err("The worker can no longer serve this context window.".into());
            }
            self.record_redirect(self.retirement_ticket(Box::new(())));
            return Err("The worker can no longer serve this context window.".into());
        }
        let Some(order) = &self.order else {
            return Ok(());
        };
        // A best-effort count may fall back to an estimate. Keep the first
        // refusal latched so the route still cannot send a summary or answer.
        if self.redirected.lock().expect("GPU redirect").is_some() {
            return Err("The GPU assignment changed before dispatch.".into());
        }
        if let Some(ticket) = order.redirect() {
            self.record_redirect(ticket);
            return Err("The GPU assignment changed before dispatch.".into());
        }
        Ok(())
    }

    fn protect(
        self: &Arc<Self>,
        provider: quip_models::OpenAiProvider,
    ) -> quip_models::OpenAiProvider {
        if self.order.is_none() {
            if self.check_window() {
                let gate = Arc::downgrade(self);
                return provider.with_llama_dispatch_guard(
                    move || {
                        gate.upgrade()
                            .ok_or_else(|| {
                                ModelError::new(ErrorKind::Cancelled, "The worker route expired.")
                            })?
                            .check_redirect()
                            .map_err(|reason| ModelError::new(ErrorKind::Cancelled, reason))
                    },
                    std::future::pending,
                );
            }
            return provider;
        }
        let gate = Arc::downgrade(self);
        let current = move || {
            gate.upgrade()
                .ok_or_else(|| ModelError::new(ErrorKind::Cancelled, "The GPU route expired."))
        };
        let waiting = current.clone();
        provider.with_llama_dispatch_guard(
            move || {
                current()?
                    .check_redirect()
                    .map_err(|message| ModelError::new(ErrorKind::Cancelled, message))
            },
            move || {
                let gate = waiting();
                async move {
                    let gate = match gate {
                        Ok(gate) => gate,
                        Err(error) => return error,
                    };
                    let order = gate.order.as_ref().expect("managed GPU order");
                    let ticket = order.reroute().await;
                    gate.record_redirect(ticket);
                    ModelError::new(
                        ErrorKind::Cancelled,
                        "The GPU assignment changed before dispatch.",
                    )
                }
            },
        )
    }
}

impl InferenceGate for HealthGate {
    fn hardware(&self) -> Option<GenerationHardware> {
        self.gate.hardware()
    }

    fn needs_fresh_assignment(&self) -> bool {
        self.gate.needs_fresh_assignment()
    }

    fn pool(&self) -> Option<&dyn quip_agent::executor::PoolAdmission> {
        self.gate.pool()
    }

    fn acquire(&self) -> std::result::Result<Box<dyn Send>, String> {
        self.gate.acquire()
    }

    fn check_dispatch(
        &self,
    ) -> std::pin::Pin<Box<dyn Future<Output = std::result::Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            // The watch can change while the backend admission future
            // runs. Preserve the ticket on this final pre-send check.
            self.check_redirect()?;
            let check = self.gate.check_dispatch().await;
            self.check_redirect()?;
            check?;
            // A compaction can make many model calls before its checkpoint.
            // Only a queued assignment should yield for optional growth.
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            if let Some(order) = &self.order {
                order.admitted();
            }
            if let Some(run) = self.run
                && let Some(row) = self
                    .activity
                    .runs
                    .lock()
                    .expect("engine activity mutex")
                    .by_run
                    .get_mut(&run)
            {
                row.admitted = true;
            }
            Ok(())
        })
    }

    fn reassign_before_send(&self) -> Option<Box<dyn Send>> {
        let ticket = self
            .redirected
            .lock()
            .expect("GPU redirect")
            .take()
            .or_else(|| {
                self.gate
                    .reassign_before_send()
                    .map(|proof| self.retirement_ticket(proof))
            })?;
        Some(Box::new((ticket, self.claim.clone())))
    }

    fn reassign_refused(&self) -> Option<Box<dyn Send>> {
        // Never read the current GPU choice here. A change after a send
        // cannot turn a lost response into proof that no bytes were sent.
        let ticket = self
            .redirected
            .lock()
            .expect("GPU redirect")
            .take()
            .or_else(|| {
                self.gate
                    .reassign_refused()
                    .map(|proof| self.retirement_ticket(proof))
            })?;
        Some(Box::new((ticket, self.claim.clone())))
    }

    fn reroute(&self) -> quip_agent::executor::Reroute<'_> {
        Box::pin(async move {
            // Admitted streams can finish. Wake unsent assignments for
            // every alias on the same router, including settings holds
            // that are currently outside the admission queue.
            let switch = async {
                match &self.order {
                    Some(order) => order.reroute().await,
                    None => std::future::pending().await,
                }
            };
            let ticket = tokio::select! {
                biased;
                ticket = switch => ticket,
                () = self.activity.retiring.cancelled() => self.retirement_ticket(Box::new(())),
            };
            Box::new((ticket, self.claim.clone())) as Box<dyn Send>
        })
    }

    fn report_backend_limit(&self, tokens: u64) -> std::result::Result<bool, String> {
        let _runs = self.activity.runs.lock().expect("engine activity mutex");
        if self.activity.revoked.is_cancelled() {
            return Ok(true);
        }
        if self
            .health
            .as_ref()
            .is_some_and(|health| health.limit_backend(tokens))
        {
            return Ok(true);
        }
        // An untracked temporary worker cannot lower the ordinary
        // generation's capacity or safely retry the same assignment.
        Err(EngineRoutes::UNTRACKED_WINDOW.into())
    }

    fn capacity_error(&self, prompt_tokens: u64, error: &ModelError) {
        let kind = match error.kind {
            ErrorKind::ContextOverflow => CapacityErrorKind::ContextOverflow,
            _ => CapacityErrorKind::MemoryAdmission,
        };
        if let Some(health) = &self.health {
            // Revoking a generation takes the same lock. A callback
            // either finishes before retirement or leaves the next
            // generation's health and saved measurements untouched.
            let _runs = self.activity.runs.lock().expect("engine activity mutex");
            if !self.activity.revoked.is_cancelled() {
                health.capacity_error_at(prompt_tokens, kind, self.run, self.window);
            }
        }
        self.gate.capacity_error(prompt_tokens, error);
    }
}

/// How often a probe's drain looks at local inference again.
const IDLE_POLL: Duration = Duration::from_millis(100);

/// Time before retrying a deferred swap, including a failed stop check.
const SWAP_RETRY: Duration = Duration::from_secs(5);

/// A cancelled stream has already exceeded the ledger's drain bound.
/// Aggregate backend activity cannot tell us whether it is safe to stop.
const ORPHANED_DRAIN: &str = "The engine has not confirmed that an interrupted request finished. Retry when the engine is idle.";

/// How long after a swap whose generation did not start it is tried
/// again, doubling with each such swap in a row up to
/// [`SWAP_FAILED_PAUSE_MAX`].
const SWAP_FAILED_PAUSE: Duration = Duration::from_secs(30);
const SWAP_FAILED_PAUSE_MAX: Duration = Duration::from_secs(30 * 60);

/// A capacity probe's hold on dispatch (design section 8.1).
struct Dispatch {
    /// New turns, goal continuations, agent turns and summaries wait.
    closed: AtomicBool,
    /// A probe holds the engine: requests wait on the transition rather
    /// than meeting a stopped engine, so goals are not parked as if it were
    /// disabled.
    probing: AtomicBool,
    /// Turns and summaries the supervisor runs, which the server loop
    /// publishes before each wait.
    owners: watch::Sender<usize>,
    /// The progress of the probe that holds dispatch, which a refused turn
    /// is told.
    progress: Mutex<Option<watch::Receiver<ProbeProgress>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Profile {
    Ordinary,
    /// Reusable while the primary is serving a single small request.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    SingleCard,
    /// Independent routers sharing the ordinary catalog and the request queue.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    Copies,
    /// Closed to new assignments. Restore the ordinary catalog on drain.
    Draining,
}

struct Generation {
    profile: Profile,
    inference: ManagedInference,
    /// The context capacity, per-chat ceilings and display profile this
    /// generation launched with.
    capacity: Arc<GenerationCapacity>,
    activity: Arc<GenerationActivity>,
}

#[derive(Default)]
struct GenerationActivity {
    dflash_ready: Arc<AtomicBool>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    peers: Option<super::linux_managed::single::PeerCheck>,
    available: Arc<tokio::sync::Notify>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    small: Arc<()>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    gpu_wait: AtomicBool,
    revoked: Cancellation,
    // Unlike revocation, retirement only redirects unsent work.
    retiring: Cancellation,
    runs: Mutex<RouteActivity>,
}

// Dropped after the slot assignment. Wake the head of the ordinary
// FIFO even on cancellation before the backend permit was acquired.
struct CopyRelease(Arc<tokio::sync::Notify>);

impl Drop for CopyRelease {
    fn drop(&mut self) {
        self.0.notify_waiters();
    }
}

#[derive(Default, Clone)]
struct RouteActivity {
    by_run: std::collections::BTreeMap<RunId, RouteStatus>,
    // A private route or a summary without a run can also own a slot.
    // Count them when resolving ownership without exposing them as rows.
    pooled: std::collections::BTreeMap<SessionId, usize>,
}

#[derive(Clone, Copy)]
struct RouteStatus {
    session: Option<SessionId>,
    pooled: bool,
    admitted: bool,
}

#[derive(Default)]
struct RequestSnapshot {
    counts: (u64, u64),
    assignments: Vec<EngineAssignment>,
    pool: Option<EnginePool>,
}

/// The ordinary catalog can outlive its worker across a probe, a dedicated
/// window or a relaunch. Pin the identity, never the worker or its leases.
pub(crate) struct ChildLoadSnapshot<'a> {
    routes: &'a EngineRoutes,
    activity: Arc<GenerationActivity>,
}

impl ChildLoadSnapshot<'_> {
    /// Read load only after the caller has resolved the model and grants.
    pub(crate) fn current(
        &self,
        model: &str,
        child: Option<(SessionId, u64)>,
    ) -> Option<(ChildLoad, Option<u16>)> {
        let active = self.routes.current.lock().expect("engine routes mutex");
        let current = active.as_ref()?;
        if self.routes.child_dispatch_held()
            || !Arc::ptr_eq(&self.activity, &current.activity)
            || current.profile == Profile::Draining
            || current.activity.retiring.is_cancelled()
            || current.activity.revoked.is_cancelled()
            || self.routes.removals.withdrawn(model)
        {
            return None;
        }
        let limit = current.capacity.of(model).0.limit;
        let child = child.filter(|&(_, tokens)| (1..=limit).contains(&tokens));
        let (mut load, room) = current.inference.child_load_priced(model, child)?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if current.profile == Profile::Copies {
            load.current_copy_window_tokens = Some(limit);
        }
        load.waiting += self.routes.removals.waiting(model);
        let parallel = room.filter(|_| load.waiting == 0);
        Some((load, parallel))
    }
}

impl EngineRoutes {
    fn new(
        backend: EngineBackend,
        capacity: Arc<GenerationCapacity>,
        health: Arc<HealthMonitor>,
    ) -> Self {
        Self {
            backend,
            current: Mutex::default(),
            windows: window::Windows::default(),
            gpus: Arc::default(),
            capacity: Mutex::new(capacity),
            health,
            inventory: Mutex::new(Inventory::new()),
            removals: Default::default(),
            generations: watch::channel(0).0,
            wanted: Arc::default(),
            reread: AtomicBool::new(false),
            swapping: AtomicBool::new(false),
            swap_stopped: Mutex::new(false),
            transition: Arc::default(),
            dispatch: Dispatch {
                closed: AtomicBool::new(false),
                probing: AtomicBool::new(false),
                owners: watch::channel(0).0,
                progress: Mutex::default(),
            },
        }
    }

    /// A probe can hold requests even when no generation can serve them.
    fn has_published_generation(&self) -> bool {
        self.current.lock().expect("engine routes mutex").is_some()
    }

    /// Whether a model request can expect an engine: one is published, or a
    /// capacity probe holds requests until production is back.
    pub fn is_available(&self) -> bool {
        self.has_published_generation()
            || self.dispatch.probing.load(Ordering::Acquire)
            || self.windows.switching.load(Ordering::Acquire)
    }

    /// A capacity probe holds new turns, goal continuations, agent turns
    /// and summaries until it ends.
    pub(crate) fn dispatch_closed(&self) -> bool {
        self.dispatch.closed.load(Ordering::Acquire)
    }

    /// A probe or swap may hold new requests while the old worker is
    /// still published. Never wait on that transition for an estimate.
    pub(crate) fn child_dispatch_held(&self) -> bool {
        self.dispatch_closed()
            || self.dispatch.probing.load(Ordering::Acquire)
            || self.swapping.load(Ordering::Acquire)
            || self.transition.try_lock().is_err()
    }

    /// Why a new turn or summary is refused while a capacity probe holds
    /// dispatch: what the probe is doing, and to retry.
    pub(crate) fn probe_hold(&self) -> Option<String> {
        if !self.dispatch_closed() {
            return None;
        }
        let progress = self
            .dispatch
            .progress
            .lock()
            .expect("probe progress mutex")
            .as_ref()
            .map(|progress| progress.borrow().clone());
        Some(probe::hold_message(progress.as_ref()))
    }

    /// Tell turns refused from now on how `progress` goes, or nothing.
    fn follow_probe(&self, progress: Option<watch::Receiver<ProbeProgress>>) {
        *self.dispatch.progress.lock().expect("probe progress mutex") = progress;
    }

    /// Publish how many turns and summaries the supervisor runs.
    pub(crate) fn set_owners(&self, owners: usize) {
        self.dispatch.owners.send_if_modified(|current| {
            let changed = *current != owners;
            *current = owners;
            changed
        });
    }

    fn close_dispatch(&self) {
        self.dispatch.closed.store(true, Ordering::Release);
    }

    fn open_dispatch(&self) {
        self.dispatch.closed.store(false, Ordering::Release);
    }

    fn set_probing(&self, probing: bool) {
        self.dispatch.probing.store(probing, Ordering::Release);
    }

    pub(crate) fn is_idle(&self) -> bool {
        *self.dispatch.owners.borrow() == 0 && self.local_activity() == (0, 0)
    }

    /// A probe owns the controller while draining. Give it back when
    /// a waiting chat needs a profile switch to finish its turn.
    fn drain_ready(&self) -> bool {
        self.is_idle() || self.probe_conflict().is_some()
    }

    async fn idle(&self) {
        let mut owners = self.dispatch.owners.subscribe();
        loop {
            owners.borrow_and_update();
            if self.drain_ready() {
                return;
            }
            tokio::select! {
                _ = owners.changed() => {}
                () = tokio::time::sleep(IDLE_POLL) => {}
            }
        }
    }

    /// Replace what chats see of a stopped engine's capacity.
    fn show_capacity(&self, capacity: Arc<GenerationCapacity>) {
        self.removals.serving(&capacity);
        *self.capacity.lock().expect("engine capacity mutex") = capacity;
    }

    /// The current generation's capacity, which stays the last one's while
    /// the engine is stopped. `ChatModelState` and `GetDisplayProfile` read it.
    pub(crate) fn capacity(&self) -> Arc<GenerationCapacity> {
        self.capacity.lock().expect("engine capacity mutex").clone()
    }

    fn publish(&self, inference: ManagedInference, capacity: Arc<GenerationCapacity>) {
        self.publish_generation(inference, capacity, false);
    }

    fn publish_generation(
        &self,
        inference: ManagedInference,
        capacity: Arc<GenerationCapacity>,
        keep_pending: bool,
    ) {
        self.show_capacity(capacity.clone());
        let activity = Arc::new(GenerationActivity::default());
        let observer = Arc::downgrade(&activity);
        let health = self.health.clone();
        if let Some(companion) = &inference.dflash {
            companion.clone().start(
                activity.revoked.clone(),
                activity.dflash_ready.clone(),
                self.wanted.clone(),
            );
        }
        inference.observe_fixed(&self.wanted, &activity.retiring);
        inference.observe_pool(move |kind| {
            // Polling a cancelled stream can outlive publication. Serialize
            // with withdrawal just as for a single request's capacity error.
            if let Some(active) = observer.upgrade() {
                let _runs = active.runs.lock().expect("engine activity mutex");
                if !active.revoked.is_cancelled() {
                    health.pool_event(kind);
                }
            }
        });
        let replaced = self
            .current
            .lock()
            .expect("engine routes mutex")
            .replace(Generation {
                profile: Profile::Ordinary,
                inference,
                capacity,
                activity,
            });
        assert!(replaced.is_none(), "engine generation still published");
        self.windows.stale.store(false, Ordering::Release);
        // A GPU or window transition restores exactly the prior workers.
        // Pending installations still need their own drain and rollback.
        if !keep_pending {
            self.inventory().clear();
        }
        self.generations.send_modify(|count| *count += 1);
    }

    fn served_ids(&self) -> Vec<String> {
        self.removals
            .listed(&self.capacity())
            .iter()
            .map(|model| model.id.clone())
            .collect()
    }

    fn revoke(&self) -> Vec<RunId> {
        self.gpus.stopped();
        self.windows.cancel_pending();
        self.withdraw_generation()
    }

    fn withdraw_generation(&self) -> Vec<RunId> {
        let affected = {
            let mut routes = self.current.lock().expect("engine routes mutex");
            routes.take().map_or_else(Vec::new, |generation| {
                let runs = generation
                    .activity
                    .runs
                    .lock()
                    .expect("engine activity mutex");
                generation.inference.close_fixed();
                generation.activity.revoked.cancel();
                runs.by_run.keys().copied().collect()
            })
        };
        self.generations.send_modify(|count| *count += 1);
        affected
    }

    fn inventory(&self) -> std::sync::MutexGuard<'_, Inventory> {
        self.inventory.lock().expect("engine inventory mutex")
    }

    /// The local models chats can choose: those the current generation
    /// serves, which stay the last one's while the engine is stopped, and
    /// then those installed since, which the next generation serves.
    pub(crate) fn local_models(&self) -> Arc<[ChatModel]> {
        let served = self.removals.listed(&self.capacity());
        let inventory = self.inventory();
        if inventory.added.is_empty() {
            return served;
        }
        let added = inventory
            .added
            .iter()
            .filter(|row| !served.iter().any(|model| model.id == row.id));
        served.iter().chain(added).cloned().collect()
    }

    /// A fixed pool has one instance even when it can serve many
    /// requests. Only its live ledger can raise the ordinary instance
    /// count. An inventory preview or dedicated window cannot do that.
    pub(crate) fn agent_sequences(&self) -> u32 {
        let active = self.current.lock().expect("engine routes mutex");
        if let Some(current) = active
            .as_ref()
            .filter(|current| current.profile != Profile::Draining)
        {
            return current
                .capacity
                .models
                .first()
                .filter(|model| !self.removals.withdrawn(&model.id))
                .and_then(|model| current.inference.checked_sequences(&model.id))
                .unwrap_or(current.capacity.capacity.instances);
        }
        drop(active);
        self.capacity().capacity.instances
    }

    /// Use each model's dispatch limit for its child grants too.
    pub(crate) fn child_grants(
        &self,
        policy: &mut quip_store::AgentPolicy,
        default: Option<&str>,
        turn: &crate::execution::ContextChoices,
    ) {
        for (id, grants) in self.child_windows(turn) {
            if policy.context_grants.is_none() || default == Some(&id) {
                policy.context_grants = Some(grants.clone());
            }
            policy.context_by_model.insert(id, grants);
        }
    }

    pub(crate) fn child_windows(
        &self,
        turn: &crate::execution::ContextChoices,
    ) -> Vec<(String, quip_store::ContextGrantTable)> {
        // A temporary profile serves one request. It must never change
        // the default inherited by a child, even during its launch.
        let capacity = self.capacity();
        let available = self.is_available();
        self.removals
            .listed(&capacity)
            .iter()
            .map(|model| {
                let (limits, choices) = capacity.of(&model.id);
                let model_limit = limits.model_limit.unwrap_or(limits.configured);
                let grants = if !available {
                    quip_store::ContextGrantTable::Stopped { model_limit }
                } else {
                    let cap = choices.dispatch_limit(self.health_cap(&capacity, &model.id));
                    let fallback = model
                        .local
                        .is_some_and(|info| info.receipt == quip_types::LocalReceipt::Fallback);
                    choices.refit_for_model(turn, &model.id).child_grants(
                        Some(cap),
                        model_limit,
                        fallback,
                    )
                };
                (model.id.clone(), grants)
            })
            .collect()
    }

    /// Temporary windows never contribute to an ordinary model's cap.
    fn model_health<'a>(
        &'a self,
        capacity: &'a GenerationCapacity,
        model: &str,
    ) -> Option<&'a Arc<HealthMonitor>> {
        capacity
            .other_health(model)
            .or_else(|| (model.is_empty() || self.health.tracks(model)).then_some(&self.health))
    }

    /// Use the same cap for selection and dispatch.
    fn health_cap(&self, capacity: &GenerationCapacity, model: &str) -> Option<u64> {
        self.model_health(capacity, model)
            .and_then(|monitor| monitor.cap())
    }

    /// The per-chat ceilings of `model`: the current generation's, or for a
    /// model only the next generation serves, the next one's.
    pub(crate) fn choices_of(&self, model: &str) -> crate::execution::ContextChoices {
        let mut current = self.capacity();
        if (!current.serves(model) || self.removals.withdrawn(model))
            && let Some(next) = self.inventory().next.clone()
            && next.serves(model)
        {
            current = next;
        }
        let health = self.model_health(&current, model);
        current.of(model).1.with_engine_limits(
            health.and_then(|monitor| monitor.cap()),
            health.and_then(|monitor| monitor.backend_limit()),
        )
    }

    /// Note that a turn's saved default model is `model`. One that is not
    /// listed may have been installed since the installed models were last
    /// read, so they are read again.
    pub(crate) fn note_default(&self, model: &str) {
        if !self.local_models().iter().any(|row| row.id == model) {
            self.request_reread();
        }
    }

    /// Have the installed models read again soon, as when a client lists
    /// the chat models: `quip model download` in a terminal installs one
    /// without the daemon. The daemon reads them at most once every few
    /// seconds.
    pub(crate) fn request_reread(&self) {
        self.reread.store(true, Ordering::Release);
        self.wanted.notify_one();
    }

    /// Whether the installed models were asked to be read again since the
    /// last call.
    pub(crate) fn take_reread(&self) -> bool {
        self.reread.swap(false, Ordering::AcqRel)
    }

    /// Resolves when a request waits for a model only the next generation
    /// serves, or the installed models are to be read again.
    pub(crate) async fn wanted(&self) {
        self.wanted.notified().await;
    }

    /// List the models `next` serves beyond those the current generation
    /// does, as the next generation adds them.
    fn set_next(&self, next: Arc<GenerationCapacity>) {
        let served = self.removals.listed(&self.capacity());
        let added: Vec<ChatModel> = next
            .models
            .iter()
            .filter(|row| !served.iter().any(|model| model.id == row.id))
            .cloned()
            .collect();
        let mut inventory = self.inventory();
        // A pending installation can lose verification before the swap.
        // Its waiter must recheck even if no generation will now launch.
        let lost = inventory
            .added
            .iter()
            .any(|old| !added.iter().any(|row| row.id == old.id));
        if !added.is_empty() {
            inventory.added = added;
            inventory.next = Some(next);
        } else if lost {
            // An unchanged model list must not erase the retry delay
            // from a busy router or failed worker replacement.
            inventory.clear();
        }
        drop(inventory);
        if lost {
            self.generations.send_modify(|count| *count += 1);
        }
    }

    /// Where the swap to a generation that serves the added models stands
    /// (design section 7.3): due at a drain point, when no request runs or
    /// waits on the engine and either no model is loaded or a request waits
    /// for an added model; or once such a request has waited the whole
    /// bound, when the swap takes a request boundary. Only a request that
    /// still waits counts: one whose turn was cancelled does not.
    pub(crate) fn swap_check(&self) -> SwapCheck {
        // Restore the sole 1M worker before another transition. A queued
        // window, however, must use the newly selected GPUs.
        if !self.temporary_window() {
            if let Some(check) = self.gpu_check() {
                return check;
            }
            // A read in progress or a refused edit cannot be bypassed by
            // opening a dedicated window or installing another model.
            if self.gpus.tightened() {
                return SwapCheck::None;
            }
        }
        if let Some(check) = self.window_check() {
            return check;
        }
        // Uncertain fixed-slot sends can outlive priority status reads.
        // Replace this router once other requests and drain leases settle,
        // even when the installed model list has not changed.
        if self.retiring_fixed() {
            let delayed = self
                .inventory()
                .retry_at
                .is_some_and(|at| Instant::now() < at);
            return if !delayed && self.local_activity() == (0, 0) {
                SwapCheck::Due
            } else {
                SwapCheck::Waiting
            };
        }
        // A paired worker that failed verification can try again at a
        // drained request boundary. Inventory, GPU and window changes
        // keep their existing priority. Never stall an active answer.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if !self.temporary_window()
            && let Some(check) = self.pair_retry_check()
        {
            return check;
        }
        let dflash = self.dflash_ready();
        let (wanted_since, swap_wait) = {
            let inventory = self.inventory();
            if inventory.added.is_empty() && !dflash {
                return SwapCheck::None;
            }
            if inventory.retry_at.is_some_and(|at| Instant::now() < at) {
                return SwapCheck::Waiting;
            }
            let wanted_since = inventory.wanted_since.filter(|_| inventory.waiters > 0);
            (wanted_since, inventory.swap_wait)
        };
        if self.current.lock().expect("engine routes mutex").is_none() {
            // A stopped engine serves them when it starts.
            return SwapCheck::None;
        }
        let drained = self.local_activity() == (0, 0);
        if drained && self.swap_wanted()
            || wanted_since.is_some_and(|since| since.elapsed() >= swap_wait)
        {
            SwapCheck::Due
        } else {
            SwapCheck::Waiting
        }
    }

    // The single-worker cooldown and a subsequent busy or failed
    // replacement both have to expire before we can try again.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn single_until(&self) -> Option<Instant> {
        if self.small_worker() {
            return None;
        }
        let at = self.gpus.retry_pair()?;
        let deferred = self.inventory().retry_at;
        Some(deferred.map_or(at, |later| at.max(later)))
    }

    // A pending GPU edit owns the next safe boundary. A busy
    // preparation on either path still gives the solo worker time
    // to serve. A probe and the dedicated window own their drains.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn solo_boundary(&self) -> Option<Instant> {
        let at = self.single_until()?;
        if self.dispatch_closed() || self.temporary_window() || self.window_check().is_some() {
            return None;
        }
        Some(self.gpus.device_retry().map_or(at, |later| at.max(later)))
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn pair_retry_check(&self) -> Option<SwapCheck> {
        let at = self.single_until()?;
        if Instant::now() < at {
            // An explicit inventory change can still run before the
            // recovery deadline. Never postpone a due check for a model
            // that was added but has no requests.
            return self
                .inventory()
                .added
                .is_empty()
                .then_some(SwapCheck::Waiting);
        }
        Some(if self.local_activity() == (0, 0) {
            SwapCheck::Due
        } else {
            SwapCheck::Waiting
        })
    }

    fn dflash_ready(&self) -> bool {
        self.current
            .lock()
            .expect("engine routes mutex")
            .as_ref()
            .is_some_and(|live| live.activity.dflash_ready.load(Ordering::Acquire))
    }

    /// Whether a swap gains anything now. A newly verified Muse drafter
    /// waits for an idle request boundary even if a model remains loaded.
    fn swap_wanted(&self) -> bool {
        // A reduced pool may fail before its next growth attempt. Replace
        // it as soon as the drain and any failed-swap backoff allow.
        if self.retiring_fixed() {
            return self
                .inventory()
                .retry_at
                .is_none_or(|at| Instant::now() >= at);
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(check) = self.pair_retry_check() {
            return check == SwapCheck::Due;
        }
        self.dflash_ready() || self.inventory().waiters > 0 || self.resident().is_none()
    }

    /// The swap's generation did not start for `reason`, and the engine
    /// serves the models it served before again. The models the swap was
    /// to add stay listed, `added` with the capacity `next` resolved for
    /// them, and the swap is tried again after a pause, which doubles with
    /// each such swap in a row; until then a request for one of them is
    /// refused with the reason. Returns the pause.
    fn swap_failed(
        &self,
        added: Vec<ChatModel>,
        next: Option<Arc<GenerationCapacity>>,
        reason: String,
        failures: u32,
    ) -> Duration {
        let mut inventory = self.inventory();
        let pause = inventory
            .failure_pause
            .saturating_mul(1 << failures.min(10))
            .min(SWAP_FAILED_PAUSE_MAX);
        inventory.added = added;
        inventory.next = next;
        let retry_at = Instant::now() + pause;
        inventory.failed = Some((reason, retry_at));
        inventory.failures = failures + 1;
        inventory.retry_at = Some(retry_at);
        pause
    }

    /// Why a request for `model` is refused instead of waiting for the next
    /// generation: the last swap's generation did not start, and the pause
    /// before it is tried again has not passed.
    fn refusal(&self, model: &str) -> Option<String> {
        let inventory = self.inventory();
        let (reason, left) = inventory.launch_failure(Instant::now())?;
        if !inventory.added.iter().any(|row| row.id == model) {
            return None;
        }
        Some(format!(
            "Quip could not start the engine with {model}: {reason}. The engine serves the \
             models it served before, and Quip tries to add {model} again in about {}; until \
             then, choose another model in /model.",
            about(left)
        ))
    }

    /// Pause after the first swap whose generation does not start by
    /// `pause` instead of 30 seconds, for the launch tests, which run on
    /// Apple silicon only.
    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn set_swap_failure_pause(&self, pause: Duration) {
        self.inventory().failure_pause = pause;
    }

    /// The swap changed nothing for `reason`, and is tried again shortly.
    /// Chats run in between: a request boundary is taken again only once a
    /// request has waited the whole bound again. The daemon's log says each
    /// new reason once.
    fn defer_swap(&self, reason: String) -> SwapEnd {
        let mut inventory = self.inventory();
        inventory.defer();
        if inventory.deferred.as_ref() != Some(&reason) {
            eprintln!("quip: the engine will retry the pending profile change: {reason}");
            inventory.deferred = Some(reason);
        }
        SwapEnd::Deferred
    }

    /// Whether a request for `model` waits for the next generation, which
    /// adds it. The first such request to wait starts the swap's bound.
    fn waits_for_next(&self, model: &str) -> bool {
        let Some(served) = self
            .current
            .lock()
            .expect("engine routes mutex")
            .as_ref()
            .map(|generation| generation.capacity.serves(model))
        else {
            // A stopped engine cannot swap, even for a reinstalled alias.
            return false;
        };
        (!served || self.removals.withdrawn(model))
            && self.inventory().added.iter().any(|row| row.id == model)
    }

    /// Let busy chats keep the engine from draining for `wait` once a
    /// request waits, instead of two minutes. The swap still waits two
    /// minutes for the requests in flight, far longer than a test waits for
    /// what ends it early.
    #[cfg(test)]
    pub(crate) fn set_swap_wait(&self, wait: Duration) {
        self.inventory().swap_wait = wait;
    }

    /// Let the swap wait for the requests in flight for `wait` instead of
    /// two minutes, for the launch tests, which run on Apple silicon only.
    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn set_drain_wait(&self, wait: Duration) {
        self.inventory().drain_wait = wait;
    }

    /// Ask the inventory swap that runs as the engine's transition to end
    /// early: one still waiting for the requests in flight changes nothing
    /// and stays pending, and one that already stopped the engine leaves
    /// it stopped (design section 7.9). Whether a swap runs.
    pub(crate) fn stop_swap(&self) -> bool {
        let mut stopped = self.swap_stopped.lock().expect("swap stop mutex");
        if !self.swapping.load(Ordering::Acquire) {
            return false;
        }
        *stopped = true;
        true
    }

    fn swap_stop_requested(&self) -> bool {
        *self.swap_stopped.lock().expect("swap stop mutex")
    }

    /// Inspect only an existing resident model. This path has no route
    /// assignment, engine transition, or model loading side effect.
    pub(crate) fn tokenizer(
        &self,
        model: &str,
        alias: &str,
    ) -> Option<quip_models::OpenAiProvider> {
        let current = self.current.lock().expect("engine routes mutex");
        let generation = current.as_ref()?;
        if generation.activity.retiring.is_cancelled() || generation.activity.revoked.is_cancelled()
        {
            return None;
        }
        generation.inference.tokenizer(model, alias)
    }

    pub(crate) fn model_load(&self, model: &str) -> quip_types::ModelLoad {
        let current = self.current.lock().expect("engine routes mutex");
        match current.as_ref() {
            None => quip_types::ModelLoad::Unloaded,
            Some(generation)
                if generation.activity.retiring.is_cancelled()
                    || generation.activity.revoked.is_cancelled() =>
            {
                quip_types::ModelLoad::Checking
            }
            Some(generation) => generation.inference.model_load(model),
        }
    }

    /// The model the current generation has loaded, as far as Quip knows.
    pub(crate) fn resident(&self) -> Option<String> {
        self.current
            .lock()
            .expect("engine routes mutex")
            .as_ref()
            .and_then(|generation| generation.inference.resident())
    }

    /// Read only the published ordinary generation, including while
    /// inventory changes are pending. A stopped engine has no live limit.
    pub(crate) fn child_load_snapshot(&self) -> Option<ChildLoadSnapshot<'_>> {
        let active = self.current.lock().expect("engine routes mutex");
        let current = active
            .as_ref()
            .filter(|current| current.profile != Profile::Draining)?;
        Some(ChildLoadSnapshot {
            routes: self,
            activity: current.activity.clone(),
        })
    }

    /// Only for routes with one permit per worker. Pooled routes instead
    /// price the child against their reservation and live memory ledger.
    pub(crate) fn independent_child_room(&self, model: &str, tokens: u64) -> Option<(u16, u16)> {
        let active = self.current.try_lock().ok()?;
        let current = active.as_ref()?;
        if self.child_dispatch_held()
            || current.profile == Profile::Draining
            || current.activity.retiring.is_cancelled()
            || current.activity.revoked.is_cancelled()
            || !(1..=current.capacity.of(model).0.limit).contains(&tokens)
            || self.removals.withdrawn(model)
        {
            return None;
        }
        let load = current.inference.child_load(model)?;
        // The parent already holds a permit. Include earlier assignments
        // waiting on a worker or a layout change before pricing new ones.
        if load.running == 0 || load.pool_tokens.is_some() {
            return None;
        }
        let occupied = load
            .running
            .saturating_add(load.waiting)
            .saturating_add(self.removals.waiting(model));
        let free = |used| u16::try_from(u64::from(load.chats_at_once).saturating_sub(used)).ok();
        Some((free(occupied)?, free(occupied - 1)?))
    }

    pub(crate) fn pool_status(&self, model: &str) -> Option<PoolStatus> {
        let active = self.current.lock().expect("engine routes mutex");
        let current = active
            .as_ref()
            .filter(|current| current.profile != Profile::Draining)?;
        current.inference.pool_status(model)
    }

    /// Orphans retain capacity but no longer count as local activity.
    /// A transition can release its waiters without evicting the engine.
    fn has_orphaned_rows(&self) -> bool {
        self.current
            .lock()
            .expect("engine routes mutex")
            .as_ref()
            .is_some_and(|generation| generation.inference.has_orphaned_rows())
    }

    fn retiring_fixed(&self) -> bool {
        self.current
            .lock()
            .expect("engine routes mutex")
            .as_ref()
            .is_some_and(|generation| generation.inference.retiring_fixed())
    }

    #[cfg(test)]
    pub(in crate::engine) fn requested_activity(&self) -> ((u64, u64), Vec<EngineAssignment>) {
        let snapshot = self.request_snapshot();
        (snapshot.counts, snapshot.assignments)
    }

    /// Join live requests to slots without touching admission or cache
    /// affinity. Release the activity lock before inspecting any ledger.
    fn request_snapshot(&self) -> RequestSnapshot {
        let current = self.current.lock().expect("engine routes mutex");
        let (waiting, mut pending) = self.windows.queued();
        let Some(generation) = current.as_ref() else {
            return RequestSnapshot {
                counts: (0, waiting),
                assignments: pending,
                ..Default::default()
            };
        };
        let runs = generation
            .activity
            .runs
            .lock()
            .expect("engine activity mutex")
            .clone();
        let mut slots = crate::engine::pool::SlotSnapshot::default();
        let (active, queued) = generation.inference.snapshot(&mut slots);
        // A run can have more than one request. Prefer its routed row
        // and apply the generation's privacy checks.
        pending.retain(|row| !runs.by_run.contains_key(&row.run));
        let assignments = runs
            .by_run
            .into_iter()
            .filter_map(|(run, row)| {
                let session = row.session?;
                let owner = if row.pooled {
                    // Attribute the charge only for one route and one live slot.
                    let mut matches = slots.owners.iter().filter(|owner| owner.session == session);
                    let first = matches.next();
                    if first.is_some()
                        && (matches.next().is_some() || runs.pooled.get(&session) != Some(&1))
                    {
                        return None;
                    }
                    first
                } else {
                    None
                };
                Some(EngineAssignment {
                    run,
                    admitted: if row.pooled {
                        owner.is_some()
                    } else {
                        row.admitted
                    },
                    slot: owner.map(|owner| owner.slot),
                    reserved_tokens: owner.map(|owner| owner.reserved_tokens),
                })
            })
            .chain(pending)
            .collect();
        RequestSnapshot {
            counts: (active, queued.saturating_add(waiting)),
            assignments,
            pool: slots
                .pool
                .filter(|_| generation.profile != Profile::Draining),
        }
    }

    fn local_activity(&self) -> (u64, u64) {
        self.current
            .lock()
            .expect("engine routes mutex")
            .as_ref()
            .map_or((0, 0), |generation| generation.inference.activity())
    }
}

struct RunAdmission {
    run: Option<RunId>,
    pooled: Option<SessionId>,
    activity: Arc<GenerationActivity>,
}

impl Drop for RunAdmission {
    fn drop(&mut self) {
        let mut runs = self.activity.runs.lock().expect("engine activity mutex");
        if let Some(run) = self.run {
            runs.by_run.remove(&run);
        }
        if let Some(session) = self.pooled {
            let count = runs.pooled.get_mut(&session).expect("pooled route");
            *count -= 1;
            if *count == 0 {
                runs.pooled.remove(&session);
            }
        }
    }
}

impl EngineRoutes {
    pub(crate) const UNTRACKED_WINDOW: &str = "This worker cannot provide the requested window. Check /model or restore capacity before resuming.";

    pub(crate) const FULL_WINDOW_UNAVAILABLE: &str = "The 1M window is unavailable. Run quip probe --full-context or select a smaller context in /model.";

    /// Route a request to the current generation. `requested` is the chat's
    /// stored context ceiling; the route carries it clamped to the limit the
    /// generation resolved for `model`, or that limit itself for a chat on
    /// automatic.
    ///
    /// A request for a model installed since the generation launched waits
    /// for the next generation, which serves it, as a request waits during
    /// any other transition. While the last swap's generation did not
    /// start, such a request is refused with why, until the swap is tried
    /// again. Without a generation, the request is refused as the engine
    /// is disabled.
    #[cfg(test)]
    pub(crate) async fn routing(
        &self,
        session: SessionId,
        run: Option<RunId>,
        private: bool,
        model: &str,
        requested: Option<u64>,
    ) -> Routing {
        self.routing_turn(
            session,
            run,
            private,
            model,
            requested,
            RouteTurn::new(session, false),
        )
        .await
    }

    pub(crate) async fn routing_turn(
        &self,
        session: SessionId,
        run: Option<RunId>,
        private: bool,
        model: &str,
        requested: Option<u64>,
        turn: RouteTurn,
    ) -> Routing {
        tokio::select! {
            biased;
            reason = self.gpus.refused() => Routing::Blocked(reason),
            route = self.route_waiting(session, run, private, model, requested, turn) => route,
        }
    }

    async fn route_waiting(
        &self,
        session: SessionId,
        run: Option<RunId>,
        private: bool,
        model: &str,
        requested: Option<u64>,
        _request: RouteTurn,
    ) -> Routing {
        // Hold the claim across both queues and the whole assignment,
        // including a handoff to the dedicated 1M worker.
        let mut claim = self.removals.claim(model);
        let queued = self
            .windows
            .waiting(if private { None } else { run }, &mut claim);
        // Count inventory waiters until they leave or are cancelled.
        let mut waiter = None;
        let (turn, transition) = loop {
            let priority = self.gpus.ticket((session, run));
            let ticket = if priority.is_none() {
                Some(self.windows.enter().await)
            } else {
                None
            };
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            let (mut ticket, mut priority) = (ticket, priority);
            // Subscribed before looking, so a generation published in
            // between is not missed.
            let mut generations = self.generations.subscribe();
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            let mut peer_read = None;
            let transition = loop {
                let transition = self.transition.lock().await;
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                let checked = peer_read.take();
                // A GPU waiter can give up its assignment while this
                // request waits. Hold our place behind older assignments
                // so new arrivals cannot pass us during the switch.
                if queued.revoked.is_cancelled()
                    || priority.as_ref().is_some_and(|ticket| ticket.revoked())
                {
                    return None.into();
                }
                if self.gpus.ahead((session, run)) {
                    drop(transition);
                    self.gpus.wait((session, run), priority.as_deref()).await;
                    continue;
                }
                // Keep incoming assignments outside the draining solo
                // generation. A backend can defer the swap without changing
                // generations, in which case promptly resume solo work.
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                if self.solo_boundary().is_some_and(|at| Instant::now() >= at) {
                    name_route_wait(TurnWait::queued(0));
                    drop(transition);
                    self.wanted.notify_one();
                    tokio::select! {
                        result=generations.changed()=>if result.is_err(){return None.into()},
                        ()=tokio::time::sleep(IDLE_POLL)=>{}
                    }
                    continue;
                }
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                {
                    // Waiters can join without the transition lock. Use one
                    // observation of demand for both the check and the drain.
                    let competing = self.small_worker()
                        && (self.windows.waiters() > 1 || self.local_activity() != (0, 0));
                    if let Some(read) = self.recheck_split(model, requested, competing, checked) {
                        // Keep our queue position while the driver reads. Check
                        // revocation, priority and the generation again on return.
                        drop(transition);
                        peer_read = tokio::select! {
                            biased;
                            () = queued.revoked.cancelled() => return None.into(),
                            observed = read => Some(observed),
                        };
                        continue;
                    }
                    if let Some(place) = self.park_split((session, run), model, requested) {
                        // Keep the older dispatch rank, never the sole window permit.
                        priority = Some(place);
                        drop(ticket.take());
                        drop(transition);
                        continue;
                    }
                    if self.draining_split() {
                        name_route_wait(TurnWait::Model);
                        drop(transition);
                        tokio::time::sleep(IDLE_POLL).await;
                        continue;
                    }
                    self.check_single_demand(model, requested, competing);
                }
                let capacity_wait = {
                    let active = self.current.lock().expect("engine routes mutex");
                    active
                        .as_ref()
                        .filter(|g| g.profile != Profile::Draining)
                        .and_then(|g| {
                            // Subscribe before reading the counts. A release on a
                            // different thread can race this routing decision.
                            let wake = g.activity.available.clone().notified_owned();
                            g.inference.copies_full(model).then_some(wake)
                        })
                };
                if let Some(available) = capacity_wait {
                    // Keep the FIFO ticket, but let a model switch or
                    // shutdown proceed while all copies are busy.
                    drop(transition);
                    name_route_wait(TurnWait::queued(0));
                    tokio::select! {
                        () = queued.revoked.cancelled() => return None.into(),
                        result = generations.changed() => if result.is_err() { return None.into() },
                        () = available => {}
                    }
                    continue;
                }
                if !self.temporary_window() && !self.retiring_fixed() {
                    break transition;
                }
                // The original profile is restored before any other
                // request receives a route. Keep FIFO order across reload.
                name_route_wait(TurnWait::queued(0));
                drop(transition);
                self.wanted.notify_one();
                if generations.changed().await.is_err() {
                    return None.into();
                }
            };
            let turn = (ticket, priority);
            if let Some(reason) = self.refusal(model) {
                return Routing::Blocked(reason);
            }
            if !self.waits_for_next(model) {
                break (turn, transition);
            }
            if self.has_orphaned_rows() {
                return Routing::Blocked(format!("Cannot load {model}. {ORPHANED_DRAIN}"));
            }
            drop(transition);
            drop(turn);
            if waiter.is_none() {
                waiter = Some(Waiter::enter(self));
                // The turn says it waits for the model to load, as it does
                // while another model unloads (design section 7.3).
                name_route_wait(TurnWait::Model);
            }
            self.wanted.notify_one();
            if generations.changed().await.is_err() {
                return None.into();
            }
        };
        drop(waiter);
        if self.removals.withdrawn(model) {
            return Routing::Blocked(format!("{model} was removed. Choose an installed model."));
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if self.small_request(model, requested) {
            let answer = self
                .windows
                .enqueue(session, run, private, model, claim, requested);
            drop(transition);
            name_route_wait(TurnWait::Model);
            self.wanted.notify_one();
            return answer.await.unwrap_or_else(|_| None.into());
        }
        if requested == Some(FULL_CONTEXT_TOKENS)
            && self.offers_full_window(model)
            && self.capacity().requires_full_window_swap(model)
        {
            let answer = self.windows.request(session, run, private, model, claim);
            drop(transition);
            name_route_wait(TurnWait::Model);
            self.wanted.notify_one();
            let mut routed = answer.await.unwrap_or_else(|_| None.into());
            if !self.temporary_window()
                && let Routing::Ready(route) = &mut routed
            {
                // A GPU change may have made the ordinary worker large
                // enough. In that case it needs the normal 1M ticket.
                let assignment = std::mem::replace(&mut route.assignment, Box::new(()));
                route.assignment = Box::new((assignment, turn));
            }
            return routed;
        }
        if requested == Some(FULL_CONTEXT_TOKENS) && !self.serves_full_window(model) {
            if !self.is_available() {
                return None.into();
            }
            return Routing::Blocked(Self::FULL_WINDOW_UNAVAILABLE.into());
        }
        #[cfg(test)]
        if let Some(workers) = self.worker_source(model) {
            // Register under the transition lock. Keep only the order and
            // removal claim while waiting for a worker or a replacement.
            let wait = match workers.register(session, private, model, requested, _request) {
                Ok(wait) => wait,
                Err(reason) => return Routing::Blocked(reason),
            };
            drop(transition);
            drop(turn);
            return self
                .assign_worker(wait, (session, run, private), model, claim)
                .await;
        }
        let mut route = self.route_current(session, run, private, model, requested, claim);
        // When the current generation already supports 1M, a later
        // request on another alias could take a slot first. Keep the
        // ticket with this assignment until release, including cancellation.
        if let Some(route) = &mut route
            && route.full_context
        {
            let assignment = std::mem::replace(&mut route.assignment, Box::new(()));
            route.assignment = Box::new((assignment, turn));
        }
        route.into()
    }

    /// [`Self::routing`], with a refusal as `None`.
    #[cfg(test)]
    pub(crate) async fn route_model(
        &self,
        session: SessionId,
        run: Option<RunId>,
        private: bool,
        model: &str,
        requested: Option<u64>,
    ) -> Option<InferenceRoute> {
        match self.routing(session, run, private, model, requested).await {
            Routing::Ready(route) => Some(*route),
            Routing::Blocked(_) => None,
        }
    }

    /// Route a request for `model` to the current generation, if one is
    /// published.
    fn route_current(
        &self,
        session: SessionId,
        run: Option<RunId>,
        private: bool,
        model: &str,
        requested: Option<u64>,
        claim: removal::Claim,
    ) -> Option<InferenceRoute> {
        self.assign_route(
            (session, run, private),
            model,
            requested,
            claim,
            |generation, window| {
                generation.inference.route_context(
                    session,
                    model,
                    requested == Some(FULL_CONTEXT_TOKENS),
                    Some(window),
                )
            },
        )
    }

    // All backends publish the assignment and the generation's admission
    // checks together. A stale worker cannot bind to a replacement generation.
    fn assign_route(
        &self,
        (session, run, private): (SessionId, Option<RunId>, bool),
        model: &str,
        requested: Option<u64>,
        mut claim: removal::Claim,
        select: impl FnOnce(&Generation, u64) -> Option<ManagedRoute>,
    ) -> Option<InferenceRoute> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        // The thread can be descheduled after the admission check.
        // An elapsed deadline must wake an unsent route immediately.
        let recheck_at = self
            .solo_boundary()
            .into_iter()
            .chain(self.placement_retry(model, requested))
            .min();
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let small = self.accepts_single(model, requested);
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let ordinary_window = self.capacity().of(model).1.effective(requested);
        let routes = self.current.lock().expect("engine routes mutex");
        let generation = routes.as_ref()?;
        let full_context = requested == Some(FULL_CONTEXT_TOKENS);
        // A request can lower only its own model's ceiling.
        let (_, choices) = generation.capacity.of(model);
        let health = if generation.profile != Profile::Ordinary {
            None
        } else {
            self.model_health(&generation.capacity, model).cloned()
        };
        let cap = health.as_ref().and_then(|monitor| monitor.cap());
        let limit = choices.dispatch_limit(cap);
        #[cfg(test)]
        let promised = generation
            .inference
            .workers
            .as_ref()
            .map(|_| requested.unwrap_or_else(|| choices.effective(None)));
        #[cfg(test)]
        if promised.is_some_and(|window| window > limit) {
            return None;
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let requested = if generation.profile == Profile::Copies {
            // A smaller Auto window keeps its original size even on a
            // worker staged for a larger explicit choice.
            if ordinary_window > limit {
                return None;
            }
            Some(ordinary_window)
        } else {
            requested
        };
        let window = choices.effective(requested).min(limit);
        let route = select(generation, window)?;
        // Publish the handoff under the same lock used by request_snapshot.
        self.windows.routed(&claim);
        claim.assigned();
        let health_run = run;
        let pooled = route.gate.pool().is_some();
        let run = (run.is_some() || pooled).then(|| {
            let mut runs = generation
                .activity
                .runs
                .lock()
                .expect("engine activity mutex");
            if pooled {
                *runs.pooled.entry(session).or_default() += 1;
            }
            if let Some(run) = run {
                runs.by_run.insert(
                    run,
                    RouteStatus {
                        session: (!private).then_some(session),
                        pooled,
                        admitted: false,
                    },
                );
            }
            RunAdmission {
                run,
                pooled: pooled.then_some(session),
                activity: generation.activity.clone(),
            }
        });
        let provider = if private {
            route.provider.without_cache_store()
        } else {
            route.provider
        };
        let claim = Arc::new(claim);
        let gate = Arc::new(HealthGate {
            // Recheck explicit growth even on single-request aliases.
            // Another request can lower this model's cap while we wait.
            shared_window: generation.inference.shared_window(model).is_some()
                || window > choices.effective(None),
            window,
            #[cfg(test)]
            promised,
            claim: claim.clone(),
            gate: route.gate,
            health,
            activity: generation.activity.clone(),
            run: health_run,
            order: {
                let order = self.gpus.order((session, health_run));
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                let order = order.map(|mut order| {
                    order.recheck_at = Mutex::new(recheck_at);
                    order
                });
                order
            },
            redirected: Mutex::default(),
        });
        Some(InferenceRoute {
            estimator: None,
            provider: gate.protect(provider).into(),
            permit: route.permit,
            gate: Some(gate),
            reasoning: None,
            context_tokens: Some(window),
            context_limit: Some(limit),
            model: None,
            policy: None,
            full_context,
            larger_policies: Vec::new(),
            revoked: generation.activity.revoked.clone(),
            assignment: Box::new((
                route.assignment,
                run,
                claim,
                // Only a live small assignment can justify recalling a blocked split.
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                small.then(|| generation.activity.small.clone()),
                CopyRelease(generation.activity.available.clone()),
            )),
            notices: Vec::new(),
        })
    }
}

pub(crate) struct EngineController {
    managed: Option<Managed>,
    external: bool,
    /// The last probe run this daemon ended, with the limits before and
    /// after it, which `probe-run.json` does not keep.
    last_probe: Option<CapacityRun>,
    /// The last probe the daemon started by itself (`auto_probe = "idle"`),
    /// kept in memory too in case its record cannot be written.
    automatic: Option<AutoProbeRecord>,
    #[cfg(test)]
    probe_script: Option<Arc<ProbeScript>>,
}

/// The launch to resume if daemon shutdown is aborted. A probe has
/// already selected the generation it must bring back.
enum Relaunch {
    Saved,
    Probe {
        devices: Option<Box<super::linux_managed::LaunchedGpus>>,
        models: Option<Vec<String>>,
    },
}

struct Managed {
    plan: Arc<EnginePlan>,
    directory: Directory,
    routes: Arc<EngineRoutes>,
    process: Option<ManagedEngine>,
    /// A reaped router with unconfirmed workers. Keep its exit checks
    /// separate from the live process whose exit the server monitors.
    retired: Option<Box<super::llama::LlamaEngine>>,
    /// A probe whose router group still owns this engine's lease.
    pending_probe: Option<Box<probe::PendingProbe>>,
    inhibited: bool,
    /// A probe or an inventory swap ended without relaunching production
    /// because the daemon was stopping, or `quip engine stop` came. If the
    /// daemon stays and nothing inhibits the engine, production is started
    /// once more, whether or not that launch succeeds.
    relaunch_pending: Option<Relaunch>,
}

/// Record what a launch with `config` applied, and start the generation's
/// health with it. The record is for doctor and crash recovery, so failing
/// to write it never fails the launch.
fn record_applied(paths: &RuntimePaths, routes: &EngineRoutes, config: &mut ExecutionConfig) {
    // A router may have started but lost the race with a stop request.
    // Publish each worker's health only once the generation is accepted.
    for (id, capacity) in &config.other_capacity {
        if let Some(monitor) = config.worker_health.get(id) {
            monitor.launched_other(config.launched.as_ref(), id, capacity);
        }
    }
    let Some(applied) = config.launched.take() else {
        return;
    };
    let measured = config.capacity.measured.map(|measured| measured.tokens);
    routes.health.launched(&applied, measured);
    if let Err(error) = write_applied(&paths.state, &applied) {
        eprintln!("quip: could not record the applied engine capacity: {error}");
    }
}

/// A process with a pending measurement is private until the exact
/// reviewed inputs are accepted. Do not publish even a diagnostic
/// for a rejected launch. A failed stop keeps its process handle.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn accept_inventory(
    paths: &RuntimePaths,
    process: &mut Option<ManagedEngine>,
) -> Result<Option<crate::capacity::ReceiptGuard>> {
    let Some(ManagedEngine::Llama(worker)) = process.as_mut() else {
        return Ok(None);
    };
    let Some(pending) = worker.pending_pair.as_ref() else {
        return Ok(None);
    };
    let guard = pending.commit(&paths.state).map_err(state_error)?;
    worker.pending_pair = None;
    Ok(Some(guard))
}

impl EngineController {
    pub async fn initialize(
        paths: &RuntimePaths,
        plan: Option<EnginePlan>,
        external: Option<ExecutionConfig>,
    ) -> Result<(Self, Option<ExecutionConfig>)> {
        Self::initialize_with_policy(paths, plan, external, false).await
    }

    pub(crate) async fn initialize_with_policy(
        paths: &RuntimePaths,
        plan: Option<EnginePlan>,
        external: Option<ExecutionConfig>,
        draining: bool,
    ) -> Result<(Self, Option<ExecutionConfig>)> {
        let Some(plan) = plan else {
            return Ok((
                Self {
                    managed: None,
                    external: external.is_some(),
                    last_probe: None,
                    automatic: None,
                    #[cfg(test)]
                    probe_script: None,
                },
                external,
            ));
        };
        let directory = Directory::open(&paths.state)
            .map_err(state_error)?
            .ok_or_else(|| state_error("private engine state directory is missing"))?;
        let inhibited = read_intent(&directory)?.is_inhibited();
        // Even an inhibited restart previews the next worker's receipts.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if matches!(&plan, EnginePlan::Llama(_)) {
            crate::capacity::ReceiptGuard::before_launch(&paths.state).map_err(state_error)?;
        }
        // A probe the previous daemon did not finish holds production's
        // lease or replaced its receipt (design section 8.4).
        let last_probe = if draining {
            if !inhibited
                || crate::capacity::read_probe_run(&paths.state)
                    .map_err(state_error)?
                    .is_some_and(|run| !run.phase.is_finished())
            {
                return Err(state_error(
                    "a managed migration requires inhibited inference and an idle probe",
                ));
            }
            None
        } else {
            probe::recover(paths).await?
        };
        let health = Arc::new(HealthMonitor::new(&paths.state));
        let mut plan = plan;
        plan.observe_health(&health);
        let (mut config, mut process) = if inhibited {
            (plan.next_execution(paths, None).await?, None)
        } else {
            match plan.launch(paths).await {
                Ok((config, process)) => (config, Some(process)),
                // A GPU choice the host cannot use, after a GPU was removed
                // or changed mode, leaves production stopped, as a failed
                // relaunch does, instead of keeping the daemon from
                // starting; the next `quip engine start` uses the choice
                // saved then.
                Err(error) => match plan.unusable_gpu_choice().await {
                    Some(reason) => {
                        eprintln!(
                            "quip: the engine did not start: {reason}. Run `quip settings set \
                             capacity.gpus all`, or choose GPUs this host can use, then `quip \
                             engine start`."
                        );
                        (plan.next_execution(paths, None).await?, None)
                    }
                    None => return Err(error),
                },
            }
        };
        let capacity = Arc::new(GenerationCapacity::with_health(
            &config,
            process.is_some().then_some(health.as_ref()),
        ));
        let mut routes = EngineRoutes::new(plan.backend(), capacity.clone(), health);
        routes.removals.restore(&directory, &capacity);
        let routes = Arc::new(routes);
        if process.is_some() {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            let _guard = match accept_inventory(paths, &mut process) {
                Ok(guard) => guard,
                Err(error) => {
                    process.as_mut().expect("new engine").force_stop().await?;
                    return Err(error);
                }
            };
            record_applied(paths, &routes, &mut config);
            routes.gpus.published(process.as_mut(), &plan);
            routes.publish(
                config
                    .managed_inference
                    .take()
                    .expect("managed inference routes"),
                capacity,
            );
        }
        let managed = Managed {
            plan: Arc::new(plan),
            directory,
            routes,
            process,
            retired: None,
            pending_probe: None,
            inhibited,
            relaunch_pending: None,
        };
        #[cfg(target_os = "linux")]
        let managed = {
            let mut managed = managed;
            if inhibited
                && !draining
                && matches!(managed.plan.as_ref(), EnginePlan::Llama(_))
                && reboot::take(&managed.directory)
                && let Err(error) = managed.start(paths).await
            {
                eprintln!(
                    "quip: could not restore the engine after reboot: {error}. Check `quip engine status`."
                );
            }
            managed
        };
        config.engine_routes = Some(managed.routes.clone());
        Ok((
            Self {
                managed: Some(managed),
                external: false,
                last_probe,
                automatic: read_auto_probe(&paths.state).ok().flatten(),
                #[cfg(test)]
                probe_script: None,
            },
            Some(config),
        ))
    }

    /// The routes of the daemon-owned engine.
    pub fn routes(&self) -> Option<Arc<EngineRoutes>> {
        self.managed.as_ref().map(|managed| managed.routes.clone())
    }

    /// Production should start again: a probe or an inventory swap skipped
    /// its relaunch for a daemon stop that did not happen, and `quip engine
    /// stop` did not inhibit the engine since.
    pub fn needs_relaunch(&self) -> bool {
        self.managed.as_ref().is_some_and(|managed| {
            managed.relaunch_pending.is_some()
                && !managed.inhibited
                && managed.process.is_none()
                && managed.pending_probe.is_none()
        })
    }

    /// Run probes with `script` instead of measuring.
    #[cfg(test)]
    pub(crate) fn script_probes(&mut self, script: Arc<ProbeScript>) {
        self.probe_script = Some(script);
    }

    pub fn process(&mut self) -> Option<&mut ManagedEngine> {
        self.managed.as_mut()?.process.as_mut()
    }

    pub fn has_process(&self) -> bool {
        self.managed
            .as_ref()
            .is_some_and(|managed| managed.process.is_some())
    }

    pub fn exited(&mut self) {
        if let Some(managed) = &mut self.managed {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            managed.routes.restore_single();
            if managed.routes.temporary_window() {
                // Keep the window closed to new routes until the regular
                // engine is restored. Cancel only the interrupted request.
                if let Some(active) = managed
                    .routes
                    .current
                    .lock()
                    .expect("engine routes mutex")
                    .as_ref()
                {
                    active.activity.revoked.cancel();
                }
                managed.routes.wanted.notify_one();
            } else {
                managed.routes.revoke();
            }
            // The router can exit on its own or after a stop request
            // timed out. Its workers need the same checks in either case.
            managed.retire_process();
        }
    }

    /// An inventory swap starts as the engine's transition: from now until
    /// [`Self::ended_swap`], [`EngineRoutes::stop_swap`] ends it early.
    pub(crate) fn begin_swap(&self) {
        if let Some(managed) = &self.managed {
            *managed.routes.swap_stopped.lock().expect("swap stop mutex") = false;
            managed.routes.gpus.snapshot_destination();
            managed.routes.swapping.store(true, Ordering::Release);
        }
    }

    /// The inventory swap that ran as the engine's transition has ended.
    pub(crate) fn ended_swap(&self) {
        if let Some(managed) = &self.managed {
            managed.routes.swapping.store(false, Ordering::Release);
            managed.routes.gpus.ended_swap();
            *managed.routes.swap_stopped.lock().expect("swap stop mutex") = false;
        }
    }

    /// A running engine stages newly installed models for a swap at a
    /// drain point. A stopped engine only shows its next launch.
    pub(crate) async fn refresh_inventory(&self, paths: &RuntimePaths) {
        let Some(managed) = &self.managed else {
            return;
        };
        // The temporary worker can exit before the restoration swap.
        // Its ordinary generation still owns the recovery inventory.
        if managed.process.is_none() && !managed.routes.temporary_window() {
            managed.show_next_capacity(paths).await;
            return;
        }
        // The swap preserves the ordinary GPUs even across a dedicated
        // window. A saved change may be blocked or still under review.
        let ordinary = managed.routes.gpus.ordinary();
        match managed.plan.next_execution(paths, ordinary).await {
            Ok(config) => managed
                .routes
                .set_next(Arc::new(GenerationCapacity::new(&config))),
            Err(error) => {
                eprintln!("quip: could not read the models installed for the engine: {error}");
            }
        }
    }

    /// Launch the generation that serves the models installed since the
    /// current one launched, at a drain point (design section 7.3). Route
    /// requests wait on the transition from here: those for an added model
    /// get the new generation, and every other chat's next request reloads
    /// its model there. Requests in flight finish first, within the bound;
    /// a swap that cannot drain changes nothing and is tried again shortly.
    /// When the next generation does not start, the engine serves the
    /// models it served before again, and the swap is tried again after a
    /// pause; only when that launch fails too does the engine stay
    /// stopped, as after a failed probe relaunch, until `quip engine
    /// start`.
    ///
    /// A lifecycle stop or restart, `quip engine stop` and the daemon's
    /// shutdown come first ([`EngineRoutes::stop_swap`]): a swap still
    /// waiting for its requests changes nothing and stays pending, and one
    /// that stopped the engine launches no generation.
    pub(crate) async fn swap_inventory(&mut self, paths: &RuntimePaths) -> Result<SwapEnd> {
        let Some(managed) = self.managed.as_mut() else {
            return Ok(SwapEnd::Unchanged);
        };
        let routes = managed.routes.clone();
        let _transition = routes.transition.lock().await;
        // A temporary window can restore the ordinary generation even
        // with no current process. Do not launch over a surviving worker.
        if let Err(error) = managed.confirm_retired().await {
            routes.revoke();
            return Err(error);
        }
        let switch_gpus = !routes.temporary_window() && routes.gpu_check().is_some();
        if switch_gpus || routes.window_check().is_some() {
            routes.windows.switching.store(true, Ordering::Release);
            let result = if switch_gpus {
                managed.switch_gpus(paths).await
            } else {
                // A watch tick since begin_swap can cancel a GPU switch
                // or change which GPUs will restore the ordinary window.
                routes.gpus.snapshot_destination();
                managed.switch_window(paths).await
            };
            routes.windows.switching.store(false, Ordering::Release);
            return result;
        }
        // The requests that made it due may have gone away while the swap
        // waited for the transition.
        if routes.swap_check() == SwapCheck::None
            || !routes.swap_wanted()
            || managed.process.is_none()
        {
            return Ok(SwapEnd::Unchanged);
        }
        let wait = routes.inventory().drain_wait;
        let deadline = Instant::now() + wait;
        while routes.local_activity() != (0, 0) {
            // The requests that waited for an added model went away while
            // the swap held new ones, and a model is loaded: the swap
            // waits for its drain point again, and they run on.
            if !routes.swap_wanted() || routes.swap_stop_requested() {
                return Ok(SwapEnd::Unchanged);
            }
            if Instant::now() >= deadline {
                return Ok(routes.defer_swap(format!(
                    "model requests were still running after {} seconds",
                    wait.as_secs()
                )));
            }
            tokio::time::sleep(IDLE_POLL).await;
        }
        if routes.swap_stop_requested() {
            return Ok(SwapEnd::Unchanged);
        }
        if routes.has_orphaned_rows() {
            // Leave the added models pending. Wake existing waiters to
            // see the same refusal as new arrivals. If the backend has
            // recovered by then they can wait for the next attempt.
            let end = routes.defer_swap(ORPHANED_DRAIN.into());
            routes.generations.send_modify(|count| *count += 1);
            return Ok(end);
        }
        // What the engine serves now, which it serves again if the next
        // generation does not start.
        let previous = routes.served_ids();
        let devices = routes.gpus.ordinary();
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let mut devices = devices;
        let (added, next, failures) = {
            let inventory = routes.inventory();
            (
                inventory.added.clone(),
                inventory.next.clone(),
                inventory.failures,
            )
        };
        let draft_only = added.is_empty() && routes.dflash_ready();
        let process = managed.process.as_mut().expect("running production engine");
        let permit = match process.prepare_stop().await {
            Ok(permit) => permit,
            Err(RuntimeError::Remote(error)) if error.code == ErrorCode::Busy => {
                return Ok(routes.defer_swap(error.message));
            }
            Err(error) => {
                // The old generation is still published. A retiring pool
                // must keep its queue closed, even before a replacement
                // has started the single-worker cooldown.
                routes.inventory().defer();
                return Err(error);
            }
        };
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if added.is_empty()
            && !routes.retiring_fixed()
            && let Some(live) = &devices
            && !routes.confirm_growth(managed.plan.clone(), live).await
        {
            return Ok(SwapEnd::Unchanged);
        }
        // The last stop check can span a settings edit. Leave this
        // generation and its queue intact for the GPU transition.
        if routes.swap_stop_requested() || !routes.gpus.window_allowed(&managed.plan) {
            drop(permit);
            return Ok(SwapEnd::Unchanged);
        }
        // An inventory refresh must not apply an untested or blocked GPU
        // edit. Keep the live snapshot and any edit observed during drain.
        routes.withdraw_generation();
        if let Err(error) = process.stop_prepared(permit).await {
            eprintln!("quip: the engine did not stop cleanly for its next generation: {error}");
            if let Err(error) = process.force_stop().await {
                routes.revoke();
                return Err(error);
            }
        }
        managed.finish_retirement().await?;
        // Keep the original inventory and every unsent ticket until a
        // replacement is published. A late rejection after startup is a
        // failed attempt just like a failed launch. Try the pinned list once.
        let mut failure = None;
        let error = loop {
            if routes.swap_stop_requested() {
                routes.revoke();
                managed.relaunch_pending = Some(Relaunch::Saved);
                managed.show_next_capacity(paths).await;
                return Ok(SwapEnd::Stopped);
            }
            // A settings edit can race a failed upgrade. The original
            // models are still known, but their device set may be forbidden.
            if let (EnginePlan::Llama(plan), Some(live)) = (managed.plan.as_ref(), &devices)
                && gpu_switch::incompatible(live, &plan.saved_choice(), Some(&plan.gpu_choice))
            {
                return Err(routes.incompatible_restore(
                    live.clone(),
                    "The GPU limits changed during recovery.",
                ));
            }
            let only = failure.as_ref().map(|_| previous.as_slice());
            // A restricted inventory is also used after a successful cache
            // operation or probe. Only an actual rollback disables the draft.
            let attempt = Box::pin(managed.relaunch_checked(
                paths,
                only,
                devices.as_ref(),
                None,
                failure.is_some(),
            ))
            .await;
            match attempt {
                Ok(()) => match failure {
                    None => return Ok(SwapEnd::Swapped),
                    Some(original) => break original,
                },
                Err(error) if managed.process.is_some() || managed.retired.is_some() => {
                    // The rejected worker is still ours. Never start another
                    // or lose the handle if it could not be reaped.
                    routes.revoke();
                    return Err(error);
                }
                Err(_) if routes.swap_stop_requested() => continue,
                Err(error) if failure.is_none() => {
                    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                    {
                        devices = devices.map(|previous| previous.after_failed_launch());
                    }
                    failure = Some(error);
                }
                Err(error) => {
                    routes.revoke();
                    managed.show_next_capacity(paths).await;
                    return Err(error);
                }
            }
        };
        if draft_only {
            eprintln!(
                "quip: Muse is available without DFlash-2. Quip will retry on the next engine start."
            );
            return Ok(SwapEnd::Reverted);
        }
        // Chats keep the models they had, and the added models wait.
        let pause = routes.swap_failed(added, next, error.to_string(), failures);
        eprintln!(
            "quip: the engine serves the models it served before, and tries to add the others \
             again in about {}",
            about(pause)
        );
        Ok(SwapEnd::Reverted)
    }

    fn unmanaged_status(&self) -> EngineStatus {
        EngineStatus {
            backend: if self.external {
                EngineBackend::External
            } else {
                EngineBackend::None
            },
            inhibited: false,
            process_id: None,
            activity: None,
            affected_runs: Vec::new(),
            gpus: Vec::new(),
            next_gpus: None,
            gpu_switch_error: None,
            gpu_budgets: Vec::new(),
            assignments: Vec::new(),
            pool: None,
            gpu_wait: None,
            probe: None,
        }
    }

    /// A watching terminal must not wait on the backend, take a
    /// transition lease, or hold up another terminal's interrupt.
    pub(crate) fn monitor(&self) -> EngineStatus {
        let Some(managed) = &self.managed else {
            return self.unmanaged_status();
        };
        let pid = managed.process.as_ref().map(|process| match process {
            ManagedEngine::Omlx(engine) => engine.pid(),
            ManagedEngine::Llama(engine) => engine.pid(),
        });
        managed.snapshot(pid, None, Vec::new())
    }

    pub async fn command(
        &mut self,
        paths: &RuntimePaths,
        command: EngineCommand,
    ) -> std::result::Result<EngineStatus, ProtocolError> {
        let Some(managed) = &mut self.managed else {
            return if command == EngineCommand::Status {
                Ok(self.unmanaged_status())
            } else {
                Err(protocol(
                    ErrorCode::InvalidRequest,
                    "no daemon-owned inference engine is configured",
                ))
            };
        };
        let routes = managed.routes.clone();
        let _transition = routes.transition.lock().await;
        let result = async {
            if matches!(
                command,
                EngineCommand::Start | EngineCommand::Stop { .. } | EngineCommand::Restart { .. }
            ) {
                managed
                    .retry_probe_stop(paths, &mut self.last_probe)
                    .await?;
            }
            let affected_runs = match command {
                EngineCommand::Status => Vec::new(),
                EngineCommand::CleanCache => {
                    Box::pin(managed.clean_cache(paths)).await?;
                    Vec::new()
                }
                EngineCommand::Start => {
                    managed.start(paths).await?;
                    Vec::new()
                }
                EngineCommand::Stop { force } => {
                    // Even if the old worker is still exiting, an explicit
                    // stop supersedes a pending restart on the next boot.
                    #[cfg(target_os = "linux")]
                    if managed.inhibited && managed.retired.is_some() {
                        managed.record_intent(true)?;
                    }
                    managed.stop(force).await?
                }
                EngineCommand::Restart { force } => {
                    #[cfg(target_os = "linux")]
                    let was_running = !managed.inhibited && managed.process.is_some();
                    let stopped = managed.stop(force).await;
                    #[cfg(target_os = "linux")]
                    if stopped.is_err()
                        && was_running
                        && managed.inhibited
                        && managed.retired.is_some()
                    {
                        reboot::remember(&managed.directory);
                    }
                    let affected = stopped?;
                    managed.start(paths).await?;
                    affected
                }
            };
            managed.status(affected_runs).await
        }
        .await;
        result.map_err(|error| match error {
            RuntimeError::Remote(error) => error,
            error => protocol(ErrorCode::Internal, error.to_string()),
        })
    }
}

impl Managed {
    fn record_intent(&mut self, inhibited: bool) -> Result<()> {
        self.directory
            .write(
                INTENT_FILE,
                if inhibited { INHIBITED } else { ENABLED },
                || Ok(()),
            )
            .map_err(state_error)?;
        #[cfg(target_os = "linux")]
        reboot::forget(&self.directory);
        self.inhibited = inhibited;
        if inhibited {
            // An explicit stop supersedes any deferred launch. A later
            // engine start must read the choice saved then.
            self.relaunch_pending = None;
        }
        Ok(())
    }

    /// Only called once the controller has reaped the router. Remove it
    /// from the server's exit monitor while keeping outstanding checks.
    fn retire_process(&mut self) {
        if let Some(ManagedEngine::Llama(engine)) = self.process.take()
            && !engine.workers_exited()
        {
            self.retired = Some(engine);
            self.relaunch_pending = None;
        }
    }

    async fn confirm_retired(&mut self) -> Result<()> {
        self.ensure_probe_stopped()?;
        if let Some(engine) = &self.retired {
            engine.confirm_worker_exit().await.map_err(state_error)?;
            self.retired = None;
        }
        Ok(())
    }

    async fn finish_retirement(&mut self) -> Result<()> {
        self.retire_process();
        if let Err(error) = self.confirm_retired().await {
            self.routes.revoke();
            return Err(error);
        }
        Ok(())
    }

    fn release_retired(&mut self) -> std::result::Result<(), ProtocolError> {
        self.ensure_probe_stopped()?;
        if let Some(engine) = &self.retired
            && !engine.workers_exited()
        {
            return Err(protocol(
                ErrorCode::Busy,
                "Quip still cannot confirm that all llama.cpp workers exited. Check the GPU driver before trying again.",
            ));
        }
        self.retired = None;
        Ok(())
    }

    async fn start(&mut self, paths: &RuntimePaths) -> Result<()> {
        self.release_retired()?;
        if self.routes.has_published_generation() {
            return Ok(());
        }
        if self.process.is_some() {
            return Err(protocol(
                ErrorCode::Busy,
                "the previous engine is still stopping; retry stop with --force",
            )
            .into());
        }
        // A hard probe rollback failure leaves Applying recoverable.
        // Start and restart share the same transition lock. Resolve it
        // before either can record the disputed candidate as applied.
        if crate::capacity::read_probe_run(&paths.state)
            .map_err(state_error)?
            .is_some_and(|run| run.phase == crate::capacity::ProbePhase::Applying)
        {
            probe::recover(paths).await?;
        }
        // Consume the deferred launch even when it fails. An explicit
        // retry can then use corrected settings.
        let (models, devices) = match self.relaunch_pending.take() {
            Some(Relaunch::Probe { models, devices }) => (models, devices),
            _ => (None, None),
        };
        let (config, process) = self
            .launch_selected_inventory(paths, models.as_deref(), devices.as_deref())
            .await?;
        self.process = Some(process);
        self.publish_generation(paths, config, models.is_some(), true, None)
            .await?;
        if models.is_some() {
            // The pending preview could have changed while shutdown was deferred.
            self.routes.request_reread();
        }
        Ok(())
    }

    /// A probe or window transition is independent of installing a
    /// model. Restore the known workers first and leave new ones queued.
    async fn launch_selected_inventory(
        &self,
        paths: &RuntimePaths,
        only: Option<&[String]>,
        devices: Option<&super::linux_managed::LaunchedGpus>,
    ) -> Result<(ExecutionConfig, ManagedEngine)> {
        match (self.plan.as_ref(), devices) {
            (EnginePlan::Llama(plan), Some(devices)) => {
                let (config, engine) = plan
                    .start_selected(paths, false, Some(devices), only)
                    .await?;
                Ok((config, ManagedEngine::Llama(Box::new(engine))))
            }
            _ => self.plan.launch_serving(paths, only).await,
        }
    }

    async fn relaunch_serving(
        &mut self,
        paths: &RuntimePaths,
        only: Option<&[String]>,
        devices: Option<&super::linux_managed::LaunchedGpus>,
    ) -> Result<()> {
        self.relaunch_checked(paths, only, devices, None, false)
            .await
    }

    async fn relaunch_checked(
        &mut self,
        paths: &RuntimePaths,
        only: Option<&[String]>,
        devices: Option<&super::linux_managed::LaunchedGpus>,
        saved: Option<&probe::SavedPlan>,
        rollback: bool,
    ) -> Result<()> {
        self.release_retired()?;
        let (config, process) = if rollback && let EnginePlan::Omlx(plan) = self.plan.as_ref() {
            let (config, engine) = plan.start_profile(paths, only, false, false).await?;
            (config, ManagedEngine::Omlx(Box::new(engine)))
        } else if let Some(candidate) = saved.and_then(|s| s.proposed_launch(&self.plan)) {
            candidate.launch(paths).await?
        } else {
            self.launch_selected_inventory(paths, only, devices).await?
        };
        self.process = Some(process);
        self.publish_generation(paths, config, only.is_some(), false, saved)
            .await?;
        self.relaunch_pending = None;
        Ok(())
    }

    /// Route chats to a launched generation and record what it applied.
    async fn publish_generation(
        &mut self,
        paths: &RuntimePaths,
        mut config: ExecutionConfig,
        keep_pending: bool,
        enable: bool,
        saved: Option<&probe::SavedPlan>,
    ) -> Result<()> {
        // The plan may have changed while acquiring the engine lease or
        // starting the new process. Discard it before publishing routes.
        let result = saved
            .map(|saved| saved.check_generation(&paths.state, &self.plan, &config))
            .transpose()
            .and_then(|guard| {
                self.commit_generation(paths, &mut config, keep_pending, enable, guard.as_ref())
            });
        if result.is_err()
            && let Some(process) = &mut self.process
        {
            // No inventory lock or stop gate may be held across this wait.
            // On failure the caller retains the handle and cannot roll back.
            process.force_stop().await?;
            self.finish_retirement().await?;
        }
        result
    }

    fn commit_generation(
        &mut self,
        paths: &RuntimePaths,
        config: &mut ExecutionConfig,
        keep_pending: bool,
        enable: bool,
        approval: Option<&probe::PublicationGuard>,
    ) -> Result<()> {
        #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
        rejoin::before_publish();
        // A stop wins before any measurement or diagnostic is written.
        // A later stop applies to the newly published generation. A failed
        // attempt leaves the decision open for the one rollback.
        let routes = self.routes.clone();
        let stopped = routes.swap_stopped.lock().expect("swap stop mutex");
        if *stopped {
            return Err(state_error("the engine swap was stopped"));
        }
        // A probe records its measured device set even if a later save
        // arrived while the cold router started. GpuSwitch::published
        // snapshots the newer choice before routes are made available.
        // It holds new work until a compatible worker is ready.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let _guard = accept_inventory(paths, &mut self.process)?;
        // A failed inventory must leave a stopped engine inhibited, including
        // after a one-shot reboot recovery. Swapping a running worker has no
        // effect on the user's saved choice.
        if enable && let Err(error) = self.record_intent(false) {
            // The rename may have succeeded before a directory sync failed.
            if self.inhibited {
                self.record_intent(true)?;
            }
            return Err(error);
        }
        let capacity = Arc::new(GenerationCapacity::with_health(
            config,
            Some(&self.routes.health),
        ));
        if let Some(approval) = approval {
            if config.managed_inference.is_none() {
                return Err(state_error("the approved engine has no managed routes"));
            }
            approval.commit()?;
        }
        record_applied(paths, &self.routes, config);
        self.routes
            .gpus
            .published(self.process.as_mut(), self.plan.as_ref());
        self.routes.publish_generation(
            config
                .managed_inference
                .take()
                .expect("managed inference routes"),
            capacity,
            keep_pending,
        );
        Ok(())
    }

    /// Show chats the capacity the next launch resolves, while production
    /// stays stopped.
    async fn show_next_capacity(&self, paths: &RuntimePaths) {
        match self.plan.next_execution(paths, None).await {
            Ok(config) => {
                self.routes
                    .show_capacity(Arc::new(GenerationCapacity::new(&config)));
                // A pending swap belongs to the generation that stopped.
                self.routes.inventory().clear();
            }
            Err(error) => eprintln!("quip: could not resolve the engine capacity: {error}"),
        }
    }

    async fn stop(&mut self, force: bool) -> Result<Vec<RunId>> {
        self.release_retired()?;
        if !force && self.routes.stop_would_interrupt() {
            let wait = self.process.as_ref().and_then(ManagedEngine::gpu_wait);
            return Err(protocol(ErrorCode::Busy, busy(wait.as_deref())).into());
        }
        let permit = match &mut self.process {
            Some(process) if !force => Some(process.prepare_stop().await?),
            _ => None,
        };
        // Keep the durable intent if termination fails or the daemon exits
        // before the child is reaped. Startup will honor the inhibition.
        self.record_intent(true)?;
        if force {
            // A forced stop interrupts the queue too. A probe can also
            // withdraw production, but its waiting chats must resume.
            self.routes.windows.interrupt_waiters();
        }
        let affected = self.routes.revoke();
        if let Some(process) = &mut self.process {
            match permit {
                Some(permit) => process.stop_prepared(permit).await?,
                None => process.force_stop().await?,
            }
        }
        self.finish_retirement().await?;
        Ok(affected)
    }

    async fn status(&mut self, affected_runs: Vec<RunId>) -> Result<EngineStatus> {
        let state = match &mut self.process {
            Some(process) => process.status().await?,
            None => None,
        };
        Ok(self.snapshot(
            state.map(|(pid, _)| pid),
            state.map(|(_, activity)| activity),
            affected_runs,
        ))
    }

    fn snapshot(
        &self,
        process_id: Option<u32>,
        activity: Option<EngineActivity>,
        affected_runs: Vec<RunId>,
    ) -> EngineStatus {
        let RequestSnapshot {
            counts: (active, queued),
            assignments,
            pool,
        } = self.routes.request_snapshot();
        let mut status = EngineStatus {
            backend: self.plan.backend(),
            inhibited: self.inhibited,
            process_id,
            activity: activity.map(|mut activity| {
                activity.active_requests = activity.active_requests.max(active);
                activity.queued_requests = activity.queued_requests.max(queued);
                activity
            }),
            affected_runs,
            gpu_wait: self.process.as_ref().and_then(ManagedEngine::gpu_wait),
            probe: None,
            gpus: Vec::new(),
            next_gpus: None,
            gpu_switch_error: None,
            gpu_budgets: Vec::new(),
            assignments,
            pool: pool.map(Box::new),
        };
        if let EnginePlan::Llama(plan) = self.plan.as_ref() {
            let live = match self.process.as_ref() {
                Some(ManagedEngine::Llama(engine)) if process_id.is_some() => {
                    engine.launched_on.as_ref()
                }
                _ => None,
            };
            status.gpu_budgets = plan.gpu_budgets(live);
        }
        self.routes.gpus.status(&mut status, self.process.as_ref());
        status
    }
}

/// `duration` in whole seconds below two minutes, else in whole minutes,
/// rounded up.
fn about(duration: Duration) -> String {
    let seconds = duration.as_secs() + u64::from(duration.subsec_nanos() > 0);
    if seconds == 1 {
        "1 second".into()
    } else if seconds < 120 {
        format!("{seconds} seconds")
    } else {
        format!("{} minutes", seconds.div_ceil(60))
    }
}

/// Why an ordinary engine stop or restart is refused while Quip inference is
/// in flight. A turn waiting for the GPU does not end while another process
/// holds the memory, so the refusal names the wait and how to end it.
fn busy(gpu_wait: Option<&str>) -> String {
    match gpu_wait {
        Some(wait) => format!(
            "a turn is waiting for the GPU: {wait} Cancel that turn, or use --force to interrupt it."
        ),
        None => "the engine has active or queued inference; use --force to interrupt it".into(),
    }
}

#[cfg(test)]
impl EngineRoutes {
    /// Routes to an engine that has no generation, as after `quip engine
    /// stop`, with the capacity `config` resolves.
    pub(crate) fn unpublished(config: &ExecutionConfig) -> Self {
        Self::new(
            EngineBackend::None,
            Arc::new(GenerationCapacity::new(config)),
            Arc::new(HealthMonitor::in_memory()),
        )
    }

    /// Routes to an engine launched with `capacity`, as after daemon startup.
    pub(crate) fn launched(inference: ManagedInference, capacity: Arc<GenerationCapacity>) -> Self {
        let routes = Self::new(
            EngineBackend::None,
            capacity.clone(),
            Arc::new(HealthMonitor::in_memory()),
        );
        routes.publish(inference, capacity);
        routes
    }

    /// The health of the published generation's configured model.
    pub(crate) fn health(&self) -> &Arc<HealthMonitor> {
        &self.health
    }

    /// Replace the published generation, as `quip engine restart` does.
    pub(crate) fn relaunch(&self, inference: ManagedInference, capacity: Arc<GenerationCapacity>) {
        self.revoke();
        self.publish(inference, capacity);
    }

    /// Withdraw the published generation, as `quip engine stop` does.
    pub(crate) fn stopped(&self) {
        self.revoke();
    }

    pub(crate) fn child_load(&self, model: &str) -> Option<ChildLoad> {
        Some(self.child_load_snapshot()?.current(model, None)?.0)
    }

    /// Dedicated windows take the ordinary route without revoking its activity.
    pub(crate) fn withdraw_for_window(&self) {
        self.windows.switching.store(true, Ordering::Release);
        self.current.lock().expect("engine routes mutex").take();
    }

    pub(crate) fn hold_for_probe(&self, request_boundary: bool) {
        if request_boundary {
            self.set_probing(true);
        } else {
            self.close_dispatch();
        }
    }

    pub(crate) fn hold_transition(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.transition.try_lock().unwrap()
    }

    pub(crate) fn withdraw_for_probe(&self) {
        self.set_probing(true);
        self.revoke();
    }

    pub(crate) fn drain_worker(&self) {
        let mut active = self.current.lock().expect("engine routes mutex");
        active.as_mut().unwrap().profile = Profile::Draining;
    }
}

#[cfg(test)]
mod tests {
    use super::busy;

    /// Clients read the intent with the daemon's parser: what `quip engine
    /// stop` and `quip engine start` write, nothing for fresh state, and the
    /// daemon's own error for anything else.
    #[test]
    fn clients_read_the_engine_intent_as_the_daemon_does() {
        use super::{
            ENABLED, EngineIntent, INHIBITED, INTENT_FILE, read_engine_intent, read_intent,
        };
        use crate::settings::filesystem::Directory;
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state dir");
        assert_eq!(
            read_engine_intent(&state).unwrap(),
            EngineIntent::Unrecorded
        );
        let directory = Directory::create(&state).unwrap();
        assert_eq!(
            read_engine_intent(&state).unwrap(),
            EngineIntent::Unrecorded
        );
        for (bytes, intent, label) in [
            (INHIBITED, EngineIntent::Inhibited, "inhibited-v1"),
            (ENABLED, EngineIntent::Enabled, "enabled-v1"),
        ] {
            directory.write(INTENT_FILE, bytes, || Ok(())).unwrap();
            assert_eq!(read_engine_intent(&state).unwrap(), intent);
            assert_eq!(intent.label(), label);
            assert_eq!(intent.is_inhibited(), intent == EngineIntent::Inhibited);
        }
        for invalid in [&b"probing-v1\n"[..], b"inhibited-v1", b"\n"] {
            directory.write(INTENT_FILE, invalid, || Ok(())).unwrap();
            let error = read_engine_intent(&state).unwrap_err();
            assert_eq!(error.to_string(), "invalid managed engine intent");
            assert_eq!(
                read_intent(&directory).unwrap_err().to_string(),
                error.to_string()
            );
        }
        // A value too long for any intent fails as the daemon's read does.
        directory
            .write(INTENT_FILE, b"inhibited-v1\nand more", || Ok(()))
            .unwrap();
        assert_eq!(
            read_engine_intent(&state).unwrap_err().to_string(),
            read_intent(&directory).unwrap_err().to_string()
        );
    }

    #[test]
    fn a_refused_stop_names_the_gpu_wait_and_how_to_end_it() {
        assert_eq!(
            busy(Some(
                "GPU has 1,100 MiB free; the 184,320-token context needs 23,968 MiB."
            )),
            "a turn is waiting for the GPU: GPU has 1,100 MiB free; the 184,320-token context \
             needs 23,968 MiB. Cancel that turn, or use --force to interrupt it."
        );
        assert_eq!(
            busy(None),
            "the engine has active or queued inference; use --force to interrupt it"
        );
    }

    /// A turn refused while a probe holds dispatch is told what the probe
    /// does, and that it may send the same command again.
    #[test]
    fn a_held_turn_is_told_what_the_probe_is_doing() {
        use crate::capacity::{
            ProbePhase,
            probe::{ProbeProgress, StepProgress},
        };
        use std::time::Duration;
        let at = |phase, step: StepProgress| {
            super::probe::hold_message(Some(&ProbeProgress {
                run_id: "run".into(),
                phase: Some(phase),
                step,
                ..ProbeProgress::default()
            }))
        };
        assert_eq!(
            super::probe::hold_message(None),
            "a hardware probe is waiting for running work to finish; retry the same command ID"
        );
        assert_eq!(
            at(ProbePhase::Pending, StepProgress::default()),
            super::probe::hold_message(None)
        );
        assert_eq!(
            at(ProbePhase::Stopping, StepProgress::default()),
            "a hardware probe is stopping the engine; retry the same command ID"
        );
        let measuring = |eta| StepProgress {
            step: 2,
            steps: 5,
            detail: "validate 262,144".into(),
            eta,
            estimate: None,
            notice: None,
        };
        assert_eq!(
            at(
                ProbePhase::Measuring,
                measuring(Some(Duration::from_secs(250)))
            ),
            "a hardware probe is measuring the engine (about 5 minutes left in this step); \
             retry the same command ID"
        );
        assert_eq!(
            at(
                ProbePhase::Deciding,
                measuring(Some(Duration::from_secs(5)))
            ),
            "a hardware probe is measuring the engine (about a minute left in this step); \
             retry the same command ID"
        );
        assert_eq!(
            at(ProbePhase::Measuring, StepProgress::default()),
            "a hardware probe is measuring the engine; retry the same command ID"
        );
        assert_eq!(
            at(ProbePhase::Applying, measuring(None)),
            "a hardware probe is starting the engine again; retry the same command ID"
        );
        assert_eq!(
            at(ProbePhase::Restoring, measuring(None)),
            "a hardware probe is starting the engine again; retry the same command ID"
        );
        for phase in [
            ProbePhase::Pending,
            ProbePhase::Measuring,
            ProbePhase::Failed,
        ] {
            assert!(quip_types::is_probe_hold(&quip_types::ProtocolError {
                code: quip_types::ErrorCode::Busy,
                message: at(phase, measuring(None)),
                detail: None,
            }));
        }
    }

    /// Each managed oMLX launch stages the capacity saved since the previous
    /// one, and chats see the generation that launched, without a daemon
    /// restart.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    mod omlx_launches {
        use super::super::*;
        use crate::{
            capacity::{
                CapacityProfile, CapacityReceipt, fingerprint,
                host::{HostFacts, MacFacts, PlatformFacts, ReadHostFacts},
                write_receipt,
            },
            engine::omlx::tests::mock_python,
            settings::ManagedOmlxSettings,
        };
        use std::{
            collections::BTreeSet, fs, num::NonZeroU32, os::unix::fs::DirBuilderExt, path::PathBuf,
        };

        const MODEL_LIMIT: u64 = 1_048_576;
        // Two copies share the 192 GiB process budget of this 256 GiB Mac.
        const TWO_COPY_WINDOW: u64 = 872_448;
        // 2026-12-09T00:00:00Z
        const MEASURED_AT: TimestampMs = 1_796_774_400_000;

        struct Fixture {
            _root: tempfile::TempDir,
            paths: RuntimePaths,
            profile: CapacityProfile,
            model: &'static str,
            /// The automatic ceiling without a matching receipt on this
            /// Mac's memory class.
            fallback: u64,
        }

        /// The sampling output limit a launch stages with `context`.
        fn output(context: u64) -> u64 {
            (context / 8).min(32_768)
        }

        impl Fixture {
            /// A Mac with room for three instances whose instance count is
            /// `instances`, or automatic.
            fn new(instances: Option<u32>) -> (Self, EnginePlan) {
                Self::on_host(instances, Arc::new(|| m5_max(0)))
            }

            /// [`Self::new`] on a Mac whose facts `host` reads.
            fn on_host(instances: Option<u32>, host: ReadHostFacts) -> (Self, EnginePlan) {
                let root = tempfile::tempdir().unwrap();
                let private = |name: &str| {
                    let path = root.path().join(name);
                    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
                    path.canonicalize().unwrap()
                };
                let (state, config) = (private("state"), private("config"));
                let mut managed = ManagedOmlxSettings::new(mock_python(&private("python")));
                managed.instances = instances.and_then(NonZeroU32::new);
                let plan = ManagedOmlxPlan::fixture(managed, &config, 256 << 30).with_host(host);
                let target = plan.capacity_target().unwrap();
                let fixture = Self {
                    _root: root,
                    paths: RuntimePaths::new(state, config).unwrap(),
                    model: quip_models::catalog::catalog_entry(&target.profile.model)
                        .unwrap()
                        .id,
                    fallback: target.fallback,
                    profile: target.profile,
                };
                (fixture, EnginePlan::Omlx(plan))
            }

            /// Save a measurement of `tokens` with `instances` instances.
            fn measure(&self, instances: u32, tokens: u64) {
                self.measure_on(&self.profile.host.clone(), instances, tokens);
            }

            /// [`Self::measure`] on the host with fingerprint `host`.
            fn measure_on(&self, host: &str, instances: u32, tokens: u64) {
                let profile = CapacityProfile {
                    host: host.into(),
                    instances,
                    ..self.profile.clone()
                };
                write_receipt(
                    &self.paths.state,
                    &CapacityReceipt::new(profile, tokens, MEASURED_AT, "fixture probe"),
                )
                .unwrap();
            }

            /// Make the next launch's oMLX exit before it is healthy.
            fn fail_next_launch(&self) {
                fs::write(self._root.path().join("python/fail-launches"), "1").unwrap();
            }

            fn generations(&self) -> BTreeSet<PathBuf> {
                let Ok(entries) = fs::read_dir(self.paths.state.join("managed-omlx")) else {
                    return BTreeSet::new();
                };
                entries
                    .map(|entry| entry.unwrap().path())
                    .filter(|path| {
                        path.file_name()
                            .unwrap()
                            .to_str()
                            .unwrap()
                            .starts_with("generation-")
                    })
                    .collect()
            }

            /// Launch through `launch` and return the generation it staged.
            async fn launch<T>(&self, launch: impl AsyncFnOnce() -> T) -> (T, PathBuf) {
                let before = self.generations();
                let result = launch().await;
                let mut added: Vec<_> = self.generations().difference(&before).cloned().collect();
                assert_eq!(added.len(), 1, "one new generation");
                (result, added.remove(0))
            }

            /// The aliases two concurrent routes for one chat reach.
            async fn routed(&self, routes: &EngineRoutes) -> BTreeSet<String> {
                let session = SessionId::new();
                let first = routes
                    .route_model(session, None, false, self.model, None)
                    .await
                    .unwrap();
                let second = routes
                    .route_model(session, None, false, self.model, None)
                    .await
                    .unwrap();
                for route in [&first, &second] {
                    assert_eq!(
                        route.gate.as_ref().unwrap().hardware(),
                        GenerationHardware::apple("Apple M5 Max")
                    );
                }
                [first, second]
                    .iter()
                    .map(|route| route.provider.model().to_owned())
                    .collect()
            }
        }

        /// The aliases and their context windows in a staged generation, and
        /// its sampling defaults.
        fn staged(generation: &Path) -> (BTreeSet<String>, BTreeSet<u64>, (u64, u64)) {
            let read = |name: &str| {
                serde_json::from_slice::<serde_json::Value>(
                    &fs::read(generation.join(name)).unwrap(),
                )
                .unwrap()
            };
            let models = read("model_settings.json");
            let models = models["models"].as_object().unwrap().values();
            let aliases = models
                .clone()
                .map(|model| model["model_alias"].as_str().unwrap().to_owned())
                .collect();
            let windows = models
                .map(|model| model["max_context_window"].as_u64().unwrap())
                .collect();
            let sampling = &read("settings.json")["sampling"];
            (
                aliases,
                windows,
                (
                    sampling["max_context_window"].as_u64().unwrap(),
                    sampling["max_tokens"].as_u64().unwrap(),
                ),
            )
        }

        fn aliases(names: &[&str]) -> BTreeSet<String> {
            names.iter().map(|name| (*name).to_owned()).collect()
        }

        async fn restart(controller: &mut EngineController, paths: &RuntimePaths) {
            controller
                .command(paths, EngineCommand::Restart { force: false })
                .await
                .unwrap();
        }

        fn cache_directory(fixture: &Fixture) -> PathBuf {
            let generations = fixture.generations();
            let settings = fs::read(generations.first().unwrap().join("settings.json")).unwrap();
            let settings: serde_json::Value = serde_json::from_slice(&settings).unwrap();
            PathBuf::from(settings["cache"]["ssd_cache_dir"].as_str().unwrap())
        }

        #[tokio::test]
        async fn cache_clean_protects_requests_and_preserves_a_deliberate_stop() {
            let (fixture, plan) = Fixture::new(None);
            let paths = &fixture.paths;
            let (mut controller, _) = EngineController::initialize(paths, Some(plan), None)
                .await
                .unwrap();
            let routes = controller.routes().unwrap();
            let before = fixture.generations();
            let cache = cache_directory(&fixture);
            let shard = cache.join("a");
            fs::DirBuilder::new().mode(0o700).create(&shard).unwrap();
            let block = shard.join(format!("{}.safetensors", "a".repeat(64)));
            fs::write(&block, b"cache block").unwrap();
            let request = routes
                .route_model(SessionId::new(), None, false, fixture.model, None)
                .await
                .unwrap();
            let error = controller
                .command(paths, EngineCommand::CleanCache)
                .await
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::Busy);
            drop(request);
            // Also check for requests seen by the backend alone.
            let mode = before.first().unwrap().join("fixture-mode");
            fs::write(&mode, "loading").unwrap();
            let error = controller
                .command(paths, EngineCommand::CleanCache)
                .await
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::Busy);
            fs::remove_file(mode).unwrap();
            assert_eq!(fixture.generations(), before);
            assert!(block.exists());

            // A request arriving after withdrawal must wait for the
            // replacement instead of seeing the engine as disabled.
            let mut generations = routes.generations.subscribe();
            let (status, route) = tokio::join!(
                async {
                    controller
                        .command(paths, EngineCommand::CleanCache)
                        .await
                        .unwrap()
                },
                async {
                    generations.changed().await.unwrap();
                    assert!(routes.is_available());
                    routes
                        .route_model(SessionId::new(), None, false, fixture.model, None)
                        .await
                }
            );
            assert!(route.is_some());
            drop(route);
            assert!(status.process_id.is_some() && !status.inhibited);
            assert!(status.affected_runs.is_empty());
            assert_eq!(
                read_engine_intent(&paths.state).unwrap(),
                EngineIntent::Unrecorded
            );
            assert!(cache.is_dir() && !block.exists());
            controller
                .command(paths, EngineCommand::Stop { force: false })
                .await
                .unwrap();
            let status = controller
                .command(paths, EngineCommand::CleanCache)
                .await
                .unwrap();
            assert!(status.inhibited && status.process_id.is_none());
            assert_eq!(
                read_engine_intent(&paths.state).unwrap(),
                EngineIntent::Inhibited
            );
            assert!(!cache.exists());
        }

        #[tokio::test]
        async fn a_refused_cache_file_still_restores_the_engine() {
            let (fixture, plan) = Fixture::new(None);
            let paths = &fixture.paths;
            let (mut controller, _) = EngineController::initialize(paths, Some(plan), None)
                .await
                .unwrap();
            let routes = controller.routes().unwrap();
            let unexpected = cache_directory(&fixture).join("notes.txt");
            fs::write(&unexpected, b"keep").unwrap();
            let (error, _) = fixture
                .launch(async || {
                    controller
                        .command(paths, EngineCommand::CleanCache)
                        .await
                        .unwrap_err()
                })
                .await;
            assert_eq!(error.code, ErrorCode::Internal);
            assert_eq!(fs::read(&unexpected).unwrap(), b"keep");
            assert!(controller.has_process() && routes.is_available());
            assert_eq!(
                fixture.routed(&routes).await,
                aliases(&["local-qwen4", "local-qwen4-2"])
            );
            assert_eq!(
                read_engine_intent(&paths.state).unwrap(),
                EngineIntent::Unrecorded
            );

            fs::remove_file(unexpected).unwrap();
            fixture.fail_next_launch();
            let error = controller
                .command(paths, EngineCommand::CleanCache)
                .await
                .unwrap_err();
            assert!(error.message.contains("quip engine start"));
            assert!(!controller.has_process() && !routes.is_available());
            assert_eq!(
                read_engine_intent(&paths.state).unwrap(),
                EngineIntent::Unrecorded
            );
            controller
                .command(paths, EngineCommand::Start)
                .await
                .unwrap();
            controller
                .command(paths, EngineCommand::Stop { force: false })
                .await
                .unwrap();
        }

        #[tokio::test]
        async fn an_automatic_count_and_context_follow_the_receipt_saved_before_each_launch() {
            let (fixture, plan) = Fixture::new(None);
            let paths = &fixture.paths;

            // Without a receipt, two aliases fit the conservative 256K window.
            let ((mut controller, config), first) = fixture
                .launch(async || {
                    EngineController::initialize(paths, Some(plan), None)
                        .await
                        .unwrap()
                })
                .await;
            let config = config.unwrap();
            let routes = config.engine_routes.clone().unwrap();
            assert_eq!(config.capacity.instances, 2);
            assert!(fixture.fallback < MODEL_LIMIT);
            assert_eq!(
                staged(&first),
                (
                    aliases(&["local-qwen4", "local-qwen4-2"]),
                    [TWO_COPY_WINDOW].into(),
                    (TWO_COPY_WINDOW, output(TWO_COPY_WINDOW))
                )
            );
            assert_eq!(routes.capacity().capacity.limit, fixture.fallback);
            assert_eq!(
                fixture.routed(&routes).await,
                aliases(&["local-qwen4", "local-qwen4-2"])
            );

            // Both aliases still have room above the measured default.
            fixture.measure(2, 262_144);
            let ((), second) = fixture
                .launch(async || restart(&mut controller, paths).await)
                .await;
            assert_eq!(
                staged(&second),
                (
                    aliases(&["local-qwen4", "local-qwen4-2"]),
                    [TWO_COPY_WINDOW].into(),
                    (TWO_COPY_WINDOW, 32_768)
                )
            );
            let capacity = routes.capacity();
            assert_eq!(
                (capacity.capacity.limit, capacity.capacity.instances),
                (262_144, 2)
            );
            assert_eq!(capacity.choices.effective(None), 262_144);
            assert_eq!(capacity.choices.dispatch_limit(None), TWO_COPY_WINDOW);
            assert_eq!(capacity.display.context_tokens, 262_144);
            assert_eq!(
                fixture.routed(&routes).await,
                aliases(&["local-qwen4", "local-qwen4-2"])
            );

            // Back to one instance: no slot for the second alias remains.
            fixture.measure(1, 131_072);
            let ((), third) = fixture
                .launch(async || restart(&mut controller, paths).await)
                .await;
            assert_eq!(
                staged(&third),
                (
                    aliases(&["local-qwen4"]),
                    [MODEL_LIMIT].into(),
                    (MODEL_LIMIT, 32_768)
                )
            );
            assert_eq!(routes.capacity().capacity.instances, 1);
            assert_eq!(routes.choices_of(fixture.model).effective(None), 131_072);
            assert!(routes.serves_full_window(fixture.model));
            assert!(!routes.offers_full_window(fixture.model));
            assert_eq!(fixture.routed(&routes).await, aliases(&["local-qwen4"]));

            // The three previous generations stay for their logs.
            let ((), fourth) = fixture
                .launch(async || restart(&mut controller, paths).await)
                .await;
            let ((), fifth) = fixture
                .launch(async || restart(&mut controller, paths).await)
                .await;
            assert_eq!(fixture.generations(), [second, third, fourth, fifth].into());
            assert!(!first.exists());

            // A stopped engine keeps showing the last generation's capacity.
            controller
                .command(paths, EngineCommand::Stop { force: false })
                .await
                .unwrap();
            assert!(!routes.is_available());
            assert_eq!(routes.capacity().capacity.limit, 131_072);
        }

        /// While the engine is inhibited, chats, `/model` and the display
        /// profile show the capacity its next start resolves, and
        /// `quip engine start` stages it.
        #[tokio::test]
        async fn an_inhibited_engine_shows_and_then_starts_with_the_capacity_it_resolves() {
            let (fixture, plan) = Fixture::new(None);
            let paths = &fixture.paths;
            fixture.measure(2, 262_144);
            Directory::open(&paths.state)
                .unwrap()
                .unwrap()
                .write(INTENT_FILE, INHIBITED, || Ok(()))
                .unwrap();
            let (mut controller, config) = EngineController::initialize(paths, Some(plan), None)
                .await
                .unwrap();
            assert!(fixture.generations().is_empty());
            let routes = config.unwrap().engine_routes.clone().unwrap();
            assert!(!routes.is_available());
            let capacity = routes.capacity();
            assert_eq!(
                (
                    capacity.capacity.limit,
                    capacity.capacity.instances,
                    capacity.display.context_tokens
                ),
                (262_144, 2, 262_144)
            );

            let (status, generation) = fixture
                .launch(async || {
                    controller
                        .command(paths, EngineCommand::Start)
                        .await
                        .unwrap()
                })
                .await;
            assert!(!status.inhibited);
            assert_eq!(staged(&generation).1, [TWO_COPY_WINDOW].into());
            assert_eq!(
                fixture.routed(&routes).await,
                aliases(&["local-qwen4", "local-qwen4-2"])
            );
            controller
                .command(paths, EngineCommand::Stop { force: false })
                .await
                .unwrap();
        }

        /// An M5 Max with 256 GiB whose GPU wired limit is `wired_limit_mb`.
        fn m5_max(wired_limit_mb: u64) -> HostFacts {
            HostFacts {
                os: "macos".into(),
                arch: "aarch64".into(),
                platform: PlatformFacts::Mac(MacFacts {
                    model: Some("Mac17,6".into()),
                    chip: Some("Apple M5 Max".into()),
                    memory_bytes: Some(256 << 30),
                    os_version: Some("27.2.1".into()),
                    wired_limit_mb: Some(wired_limit_mb),
                    translated: false,
                }),
            }
        }

        /// `sudo sysctl iogpu.wired_limit_mb=…` changes the host a receipt
        /// was measured on without a reboot. The next engine restart reads
        /// the facts again, as `quip doctor` does, so the earlier receipt
        /// stops applying and one measured after the change applies.
        #[tokio::test]
        async fn a_changed_gpu_wired_limit_applies_at_the_next_engine_restart() {
            let wired = Arc::new(Mutex::new(0));
            let reader = wired.clone();
            let (fixture, plan) =
                Fixture::on_host(None, Arc::new(move || m5_max(*reader.lock().unwrap())));
            let paths = &fixture.paths;
            fixture.measure(1, 262_144);
            let ((mut controller, config), first) = fixture
                .launch(async || {
                    EngineController::initialize(paths, Some(plan), None)
                        .await
                        .unwrap()
                })
                .await;
            let routes = config.unwrap().engine_routes.clone().unwrap();
            assert_eq!(staged(&first).1, [MODEL_LIMIT].into());
            assert_eq!(routes.capacity().capacity.limit, 262_144);

            *wired.lock().unwrap() = 110_000;
            let ((), second) = fixture
                .launch(async || restart(&mut controller, paths).await)
                .await;
            // The 256 GiB Mac's conservative fallback.
            assert_eq!(fixture.fallback, 262_144);
            assert_eq!(staged(&second).1, [TWO_COPY_WINDOW].into());
            let capacity = routes.capacity();
            assert_eq!(capacity.capacity.limit, fixture.fallback);
            assert!(capacity.capacity.ignored.is_some());

            let changed = fingerprint(&m5_max(110_000).fingerprint_facts());
            fixture.measure_on(&changed, 1, 196_608);
            let ((), third) = fixture
                .launch(async || restart(&mut controller, paths).await)
                .await;
            assert_eq!(staged(&third).1, [MODEL_LIMIT].into());
            assert_eq!(routes.capacity().capacity.limit, 196_608);
            controller
                .command(paths, EngineCommand::Stop { force: false })
                .await
                .unwrap();
        }

        impl EngineController {
            /// Install `model` beside the configured one while the engine runs.
            fn install(&self, model: &str) {
                let EnginePlan::Omlx(plan) = self.managed.as_ref().unwrap().plan.as_ref() else {
                    panic!("a managed oMLX plan");
                };
                plan.install(model);
            }
        }

        fn listed(routes: &EngineRoutes) -> Vec<String> {
            routes
                .local_models()
                .iter()
                .map(|model| model.id.clone())
                .collect()
        }

        /// A model installed while the engine runs is listed at once, and the
        /// generation that serves it launches at a drain point (design
        /// section 7.3): a chat that chose it waits for that generation, a
        /// request already in flight on another model finishes first, even
        /// past the bound, and that chat's next request reaches the new
        /// generation with no restart of the chat.
        #[tokio::test]
        async fn a_model_installed_while_the_engine_runs_joins_it_at_a_drain_point() {
            let (fixture, plan) = Fixture::new(None);
            let paths = &fixture.paths;
            let (mut controller, config) = EngineController::initialize(paths, Some(plan), None)
                .await
                .unwrap();
            let routes = config.unwrap().engine_routes.clone().unwrap();
            routes.set_swap_wait(Duration::from_millis(300));
            routes.set_drain_wait(Duration::from_millis(300));
            controller.refresh_inventory(paths).await;
            assert_eq!(listed(&routes), ["qwen4-abliterated"]);
            assert_eq!(routes.swap_check(), SwapCheck::None);

            controller.install("qwen4-standard");
            controller.refresh_inventory(paths).await;
            assert_eq!(listed(&routes), ["qwen4-abliterated", "qwen4-standard"]);
            // Its ceilings are those the next generation resolves for it.
            assert!(routes.choices_of("qwen4-standard").effective(None) > 0);

            // A request on the configured model is in flight, which loads it.
            let busy = routes
                .route_model(SessionId::new(), None, false, fixture.model, None)
                .await
                .unwrap();
            busy.gate.as_ref().unwrap().check_dispatch().await.unwrap();
            assert_eq!(routes.resident().as_deref(), Some(fixture.model));
            assert_eq!(routes.swap_check(), SwapCheck::Waiting);

            // A chat that chose the new model waits for the generation that
            // serves it.
            let waiting = tokio::spawn({
                let routes = routes.clone();
                async move {
                    routes
                        .route_model(SessionId::new(), None, false, "qwen4-standard", None)
                        .await
                        .map(|route| route.provider.model().to_owned())
                }
            });
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!waiting.is_finished());
            assert_eq!(routes.swap_check(), SwapCheck::Waiting);

            // Once it has waited the whole bound, the swap is due although
            // the engine is busy. It waits for the request in flight, again
            // at most the bound, and changes nothing while that runs.
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(routes.swap_check(), SwapCheck::Due);
            let before = fixture.generations();
            let end = controller.swap_inventory(paths).await.unwrap();
            assert!(matches!(end, SwapEnd::Deferred), "{end:?}");
            assert_eq!(fixture.generations(), before);
            assert!(routes.is_available());
            assert!(!waiting.is_finished());
            // It is tried again shortly.
            assert_eq!(routes.swap_check(), SwapCheck::Waiting);

            // The request ends, and the next try launches the generation.
            drop(busy);
            let (end, second) = fixture
                .launch(async || controller.swap_inventory(paths).await.unwrap())
                .await;
            assert!(matches!(end, SwapEnd::Swapped), "{end:?}");
            assert_eq!(
                staged(&second).0,
                aliases(&["local-qwen4", "local-qwen4-2", "local-qwen4-standard"])
            );
            assert_eq!(
                waiting.await.unwrap().as_deref(),
                Some("local-qwen4-standard")
            );
            assert_eq!(routes.swap_check(), SwapCheck::None);
            assert_eq!(listed(&routes), ["qwen4-abliterated", "qwen4-standard"]);
            assert_eq!(
                fixture.routed(&routes).await,
                aliases(&["local-qwen4", "local-qwen4-2"])
            );

            // With nothing more installed, there is nothing to swap.
            controller.refresh_inventory(paths).await;
            assert_eq!(routes.swap_check(), SwapCheck::None);
            assert!(matches!(
                controller.swap_inventory(paths).await.unwrap(),
                SwapEnd::Unchanged
            ));
            controller
                .command(paths, EngineCommand::Stop { force: false })
                .await
                .unwrap();
        }

        /// A request that waited for an added model and was cancelled no
        /// longer counts: with a model loaded and nobody waiting, the swap
        /// waits for its drain point, however long ago that request began
        /// to wait. A swap a waiting request made due ends with nothing
        /// changed once that request goes away, and new requests on the
        /// loaded model run on.
        #[tokio::test]
        async fn a_cancelled_wait_for_an_added_model_leaves_the_swap_waiting() {
            let (fixture, plan) = Fixture::new(None);
            let paths = &fixture.paths;
            let (mut controller, config) = EngineController::initialize(paths, Some(plan), None)
                .await
                .unwrap();
            let routes = config.unwrap().engine_routes.clone().unwrap();
            routes.set_swap_wait(Duration::from_millis(300));
            controller.install("qwen4-standard");
            controller.refresh_inventory(paths).await;
            let busy = |routes: Arc<EngineRoutes>| async move {
                let route = routes
                    .route_model(SessionId::new(), None, false, fixture.model, None)
                    .await
                    .unwrap();
                route.gate.as_ref().unwrap().check_dispatch().await.unwrap();
                route
            };
            let wait_for_added = |routes: Arc<EngineRoutes>| {
                tokio::spawn(async move {
                    routes
                        .route_model(SessionId::new(), None, false, "qwen4-standard", None)
                        .await
                        .is_some()
                })
            };

            // A request on the configured model is in flight, which loads
            // it, and a chat's turn that waits for the new model is
            // cancelled.
            let first = busy(routes.clone()).await;
            let waiting = wait_for_added(routes.clone());
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!waiting.is_finished());
            waiting.abort();
            assert!(waiting.await.unwrap_err().is_cancelled());
            tokio::time::sleep(Duration::from_millis(350)).await;
            assert_eq!(routes.swap_check(), SwapCheck::Waiting);
            drop(first);
            assert_eq!(routes.resident().as_deref(), Some(fixture.model));
            assert_eq!(routes.swap_check(), SwapCheck::Waiting);

            // This time the request waits the whole bound, which makes the
            // swap due, and goes away while the swap holds new requests.
            let second = busy(routes.clone()).await;
            let waiting = wait_for_added(routes.clone());
            tokio::time::sleep(Duration::from_millis(350)).await;
            assert_eq!(routes.swap_check(), SwapCheck::Due);
            let before = fixture.generations();
            let started = Instant::now();
            let (end, ()) = tokio::join!(controller.swap_inventory(paths), async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                waiting.abort();
            });
            // The swap would wait two minutes for the request in flight and
            // then end `Deferred`: `Unchanged` says the request that went
            // away ended it.
            assert!(matches!(end.unwrap(), SwapEnd::Unchanged));
            assert!(
                started.elapsed() < SWITCH_MAX_WAIT / 2,
                "{:?}",
                started.elapsed()
            );
            assert_eq!(fixture.generations(), before);
            assert_eq!(routes.swap_check(), SwapCheck::Waiting);
            let third = tokio::time::timeout(Duration::from_millis(100), async {
                routes
                    .route_model(SessionId::new(), None, false, fixture.model, None)
                    .await
            })
            .await
            .unwrap();
            assert!(third.is_some());
            drop((second, third));
            controller
                .command(paths, EngineCommand::Stop { force: false })
                .await
                .unwrap();
        }

        /// A lifecycle stop, `quip engine stop` or the daemon's shutdown
        /// ends a swap that waits for the requests in flight at once, not
        /// at its bound: nothing changes, and the swap stays pending for
        /// the request that waits for the added model. A stop asked for
        /// before the swap first runs ends it too, and outside a swap there
        /// is nothing to stop.
        #[tokio::test]
        async fn a_stop_ends_a_swap_that_waits_for_the_requests_in_flight() {
            let (fixture, plan) = Fixture::new(None);
            let paths = &fixture.paths;
            let (mut controller, config) = EngineController::initialize(paths, Some(plan), None)
                .await
                .unwrap();
            let routes = config.unwrap().engine_routes.clone().unwrap();
            routes.set_swap_wait(Duration::from_millis(300));
            controller.install("qwen4-standard");
            controller.refresh_inventory(paths).await;
            assert!(!routes.stop_swap());
            let busy = routes
                .route_model(SessionId::new(), None, false, fixture.model, None)
                .await
                .unwrap();
            busy.gate.as_ref().unwrap().check_dispatch().await.unwrap();
            let waiting = tokio::spawn({
                let routes = routes.clone();
                async move {
                    routes
                        .route_model(SessionId::new(), None, false, "qwen4-standard", None)
                        .await
                        .map(|route| route.provider.model().to_owned())
                }
            });
            tokio::time::sleep(Duration::from_millis(350)).await;
            assert_eq!(routes.swap_check(), SwapCheck::Due);

            let before = fixture.generations();
            let started = Instant::now();
            controller.begin_swap();
            let (end, stopped) = tokio::join!(controller.swap_inventory(paths), async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                routes.stop_swap()
            });
            controller.ended_swap();
            assert!(stopped);
            // The swap would wait two minutes for the request in flight and
            // then end `Deferred`: `Unchanged` says the stop ended it.
            assert!(matches!(end.unwrap(), SwapEnd::Unchanged));
            assert!(
                started.elapsed() < SWITCH_MAX_WAIT / 2,
                "{:?}",
                started.elapsed()
            );
            assert_eq!(fixture.generations(), before);
            assert!(routes.is_available());
            assert!(!waiting.is_finished());
            assert!(!routes.stop_swap());

            controller.begin_swap();
            assert!(routes.stop_swap());
            drop(busy);
            assert!(matches!(
                controller.swap_inventory(paths).await.unwrap(),
                SwapEnd::Unchanged
            ));
            controller.ended_swap();
            assert_eq!(fixture.generations(), before);
            assert_eq!(routes.swap_check(), SwapCheck::Due);

            // Without a stop, the swap launches the generation the waiting
            // request gets.
            let (end, _) = fixture
                .launch(async || {
                    controller.begin_swap();
                    let end = controller.swap_inventory(paths).await.unwrap();
                    controller.ended_swap();
                    end
                })
                .await;
            assert!(matches!(end, SwapEnd::Swapped), "{end:?}");
            assert_eq!(
                waiting.await.unwrap().as_deref(),
                Some("local-qwen4-standard")
            );
            controller
                .command(paths, EngineCommand::Stop { force: false })
                .await
                .unwrap();
        }

        /// A swap whose generation does not start launches the models the
        /// engine served before again, so chats keep their engine. The
        /// added model stays listed, and a request for it is refused with
        /// why until the swap is tried again after a pause; that swap adds
        /// it.
        #[tokio::test]
        async fn a_swap_whose_generation_does_not_start_serves_the_models_from_before() {
            let (fixture, plan) = Fixture::new(None);
            let paths = &fixture.paths;
            let (mut controller, config) = EngineController::initialize(paths, Some(plan), None)
                .await
                .unwrap();
            let routes = config.unwrap().engine_routes.clone().unwrap();
            routes.set_swap_failure_pause(Duration::from_millis(300));
            controller.install("qwen4-standard");
            controller.refresh_inventory(paths).await;
            assert_eq!(routes.swap_check(), SwapCheck::Due);

            fixture.fail_next_launch();
            let before = fixture.generations();
            let end = controller.swap_inventory(paths).await.unwrap();
            assert!(matches!(end, SwapEnd::Reverted), "{end:?}");
            assert!(controller.has_process());
            assert!(routes.is_available());
            // The failed generation keeps its log, and the one that runs
            // serves the configured model alone.
            let launched: Vec<_> = fixture.generations().difference(&before).cloned().collect();
            assert_eq!(launched.len(), 2);
            let newest = launched.iter().max().unwrap();
            assert_eq!(staged(newest).0, aliases(&["local-qwen4", "local-qwen4-2"]));
            assert_eq!(listed(&routes), ["qwen4-abliterated", "qwen4-standard"]);
            assert_eq!(
                fixture.routed(&routes).await,
                aliases(&["local-qwen4", "local-qwen4-2"])
            );
            let Routing::Blocked(reason) = routes
                .routing(SessionId::new(), None, false, "qwen4-standard", None)
                .await
            else {
                panic!("a request for the added model is refused");
            };
            assert!(
                reason.starts_with("Quip could not start the engine with qwen4-standard: ")
                    && reason.contains(
                        "Quip tries to add qwen4-standard again in about 1 second; until then, \
                         choose another model in /model."
                    ),
                "{reason}"
            );
            assert_eq!(routes.swap_check(), SwapCheck::Waiting);

            tokio::time::sleep(Duration::from_millis(350)).await;
            assert_eq!(routes.swap_check(), SwapCheck::Due);
            let (end, generation) = fixture
                .launch(async || controller.swap_inventory(paths).await.unwrap())
                .await;
            assert!(matches!(end, SwapEnd::Swapped), "{end:?}");
            assert_eq!(
                staged(&generation).0,
                aliases(&["local-qwen4", "local-qwen4-2", "local-qwen4-standard"])
            );
            assert!(
                routes
                    .route_model(SessionId::new(), None, false, "qwen4-standard", None)
                    .await
                    .is_some()
            );
            controller
                .command(paths, EngineCommand::Stop { force: false })
                .await
                .unwrap();
        }

        /// With no model loaded, the swap is due as soon as nothing runs,
        /// with no chat waiting; a stopped engine lists a model installed
        /// meanwhile and serves it from its next start.
        #[tokio::test]
        async fn an_idle_engine_swaps_at_once_and_a_stopped_one_lists_the_next_start() {
            let (fixture, plan) = Fixture::new(None);
            let paths = &fixture.paths;
            let (mut controller, config) = EngineController::initialize(paths, Some(plan), None)
                .await
                .unwrap();
            let routes = config.unwrap().engine_routes.clone().unwrap();
            assert_eq!(routes.resident(), None);
            controller.install("qwen4-standard");
            controller.refresh_inventory(paths).await;
            assert_eq!(routes.swap_check(), SwapCheck::Due);

            // A stopped engine has nothing to swap, and lists what its next
            // start serves.
            controller
                .command(paths, EngineCommand::Stop { force: false })
                .await
                .unwrap();
            assert_eq!(routes.swap_check(), SwapCheck::None);
            controller.refresh_inventory(paths).await;
            assert_eq!(listed(&routes), ["qwen4-abliterated", "qwen4-standard"]);
            let (_, generation) = fixture
                .launch(async || {
                    controller
                        .command(paths, EngineCommand::Start)
                        .await
                        .unwrap()
                })
                .await;
            assert_eq!(
                staged(&generation).0,
                aliases(&["local-qwen4", "local-qwen4-2", "local-qwen4-standard"])
            );
            assert_eq!(routes.swap_check(), SwapCheck::None);
            controller
                .command(paths, EngineCommand::Stop { force: false })
                .await
                .unwrap();
        }

        #[tokio::test]
        async fn a_pinned_count_ignores_a_receipt_measured_with_another() {
            let (fixture, plan) = Fixture::new(Some(2));
            let paths = &fixture.paths;
            fixture.measure(1, 131_072);

            let ((mut controller, config), first) = fixture
                .launch(async || {
                    EngineController::initialize(paths, Some(plan), None)
                        .await
                        .unwrap()
                })
                .await;
            let config = config.unwrap();
            let routes = config.engine_routes.clone().unwrap();
            assert_eq!(
                staged(&first),
                (
                    aliases(&["local-qwen4", "local-qwen4-2"]),
                    [TWO_COPY_WINDOW].into(),
                    (TWO_COPY_WINDOW, output(TWO_COPY_WINDOW))
                )
            );
            assert!(config.capacity.ignored.is_some());
            assert_eq!(
                fixture.routed(&routes).await,
                aliases(&["local-qwen4", "local-qwen4-2"])
            );

            // A receipt measured with the pinned count applies.
            fixture.measure(2, 262_144);
            let ((), second) = fixture
                .launch(async || restart(&mut controller, paths).await)
                .await;
            assert_eq!(staged(&second).1, [TWO_COPY_WINDOW].into());
            assert_eq!(routes.capacity().capacity.instances, 2);
            controller
                .command(paths, EngineCommand::Stop { force: false })
                .await
                .unwrap();
        }
    }
}
