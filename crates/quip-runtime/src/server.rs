use crate::{
    ExecutionConfig,
    context_page::read_context,
    engine::{
        EngineControl, EngineController, EnginePlan, EngineRequest, EngineRoutes, ManagedLlamaPlan,
        PROBE_CANCEL_BOUND, ProbeEnd, ProbeHandle, ProbeStop, SwapEnd,
        omlx::ManagedOmlxPlan,
        transitions::{self, InventoryWatch, Transition},
    },
    environment_purge,
    ephemeral::{Binding, EphemeralChats},
    execution::{Control, Supervisor, environment, goals, protocol, store_error},
    journal::{Job, JournalHandle},
    lifecycle::{Admission, Lifecycle, LifecycleControl},
    live::{LivePreviews, WaitEvents, wait_events},
    models::{ModelEnvironment, ModelService, remove::Removal},
    settings::{LiveSettings, SettingsBaseline},
    transfer::{Transfer, TransferServices},
};
use crate::{Result, RuntimeError, RuntimePaths, StateGuard, framing, now_ms};
use base64::Engine;
use quip_store::{BlobStore, Store};
use quip_types::*;
use std::{
    collections::VecDeque,
    future::Future,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{mpsc, oneshot},
    task::JoinSet,
};

mod agent_list;
mod checkout;
mod handoff;
mod secret_input;
mod secret_review;
mod uploads;

type AgentEstimate = Pin<Box<dyn Future<Output = Option<AdditionalAgents>> + Send>>;
type EstimateRequest = (SessionId, oneshot::Sender<AgentEstimate>);

/// Wait only for the optional estimate. A full queue, missing model or
/// slow lookup leaves the ordinary agent page intact.
async fn agent_room(
    requests: &mpsc::Sender<EstimateRequest>,
    parent: SessionId,
) -> Option<AdditionalAgents> {
    let (reply, result) = oneshot::channel();
    requests.try_send((parent, reply)).ok()?;
    tokio::time::timeout(Duration::from_millis(100), async {
        result.await.ok()?.await
    })
    .await
    .ok()?
}

type EngineChange = Pin<Box<dyn Future<Output = (EngineController, ChangeEnd)> + Send>>;

/// How an engine transition ended.
enum ChangeEnd {
    /// An engine command, answered once it has run.
    Command(
        EngineControl,
        std::result::Result<EngineStatus, ProtocolError>,
    ),
    /// A capacity probe.
    Probe(ProbeEnd),
    /// Production started again after a probe left it stopped for a daemon
    /// stop that did not happen.
    Relaunch(std::result::Result<EngineStatus, ProtocolError>),
    /// A swap to a generation that serves the models installed since.
    Inventory(Result<SwapEnd>),
}

/// Return true when the stop must run after the interrupted transition.
/// Refuse before signalling either kind of transition. A waiting chat
/// still owns its place even while no engine process is published.
pub(crate) fn hold_engine_stop(
    force: bool,
    routes: Option<&EngineRoutes>,
    probe: Option<&ProbeHandle>,
) -> std::result::Result<bool, ProtocolError> {
    if !force && routes.is_some_and(EngineRoutes::stop_would_interrupt) {
        return Err(protocol(
            ErrorCode::Busy,
            "the engine has active or queued inference; use --force to interrupt it",
        ));
    }
    if let Some(handle) = probe {
        handle.stop(ProbeStop::Inhibit);
        return Ok(true);
    }
    Ok(routes.is_some_and(EngineRoutes::stop_swap))
}

/// Run `command` as the engine's transition, answering `control` when it
/// ends.
fn engine_command(
    mut controller: EngineController,
    paths: &RuntimePaths,
    control: EngineControl,
    command: EngineCommand,
) -> EngineChange {
    let paths = paths.clone();
    Box::pin(async move {
        let result = controller.command(&paths, command).await;
        (controller, ChangeEnd::Command(control, result))
    })
}

/// Start production again, once, as the engine's transition.
fn relaunch(mut controller: EngineController, paths: &RuntimePaths) -> EngineChange {
    let paths = paths.clone();
    Box::pin(async move {
        let result = controller.relaunch_after_probe(&paths).await;
        (controller, ChangeEnd::Relaunch(result))
    })
}

/// Swap to a generation that serves the models installed since the current
/// one launched, as the engine's transition.
fn swap_inventory(mut controller: EngineController, paths: &RuntimePaths) -> EngineChange {
    let paths = paths.clone();
    // From now, before the swap first runs, a lifecycle stop can end it.
    controller.begin_swap();
    Box::pin(async move {
        let result = controller.swap_inventory(&paths).await;
        (controller, ChangeEnd::Inventory(result))
    })
}

/// Wait at most [`PROBE_CANCEL_BOUND`] for the running transition to end.
async fn bounded_change(
    change: &mut Option<EngineChange>,
) -> Option<(EngineController, ChangeEnd)> {
    let ended = tokio::time::timeout(PROBE_CANCEL_BOUND, change.as_mut()?)
        .await
        .ok()?;
    *change = None;
    Some(ended)
}

/// Settle a transition that ended: keep a probe's run, and return the
/// command to answer, if one ended.
fn settle_change(
    controller: &mut EngineController,
    end: ChangeEnd,
    probe: &mut Option<ProbeHandle>,
) -> Option<EngineControlReply> {
    match end {
        ChangeEnd::Command(control, result) => Some((control, result)),
        ChangeEnd::Probe(end) => {
            *probe = None;
            controller.ended_probe(&end);
            None
        }
        ChangeEnd::Relaunch(result) => {
            if let Err(error) = result {
                eprintln!(
                    "quip: could not start the engine again after a capacity probe: {error}. \
                     Run `quip engine start` to retry."
                );
            }
            None
        }
        ChangeEnd::Inventory(result) => {
            controller.ended_swap();
            match result {
                Ok(SwapEnd::Swapped) => eprintln!(
                    "quip: the engine started a generation that serves the models installed \
                     since it launched"
                ),
                // The controller's log says why a swap waits.
                Ok(
                    SwapEnd::Unchanged
                    | SwapEnd::Deferred
                    | SwapEnd::Stopped
                    | SwapEnd::Reverted
                    | SwapEnd::GpusChanged
                    | SwapEnd::WindowChanged,
                ) => {}
                Err(error)
                    if controller
                        .routes()
                        .is_some_and(|routes| routes.is_available()) =>
                {
                    eprintln!("quip: could not change the managed engine profile: {error}");
                }
                Err(error) => eprintln!(
                    "quip: could not change the managed engine profile: \
                     {error}. Run `quip engine start` to retry."
                ),
            }
            None
        }
    }
}

type EngineControlReply = (
    EngineControl,
    std::result::Result<EngineStatus, ProtocolError>,
);

/// Tool summary requests one connection may make in a second, on average
/// and at once. More are answered `Busy`, and the client asks again on a
/// later refresh.
const TOOL_SUMMARY_REQUESTS_PER_SECOND: u32 = 4;

/// Paces a connection's requests of one kind with a token bucket that holds
/// `rate` requests and refills at `rate` a second. A client that asks once
/// per tick of a `rate` Hz timer is always admitted, however late in each
/// tick it asks. A count of the last second refused such a client whenever
/// one request came sooner after its tick than the request four before it.
#[derive(Default)]
struct RequestPace {
    /// When the bucket is next full, if it is not now.
    full_at: Option<Instant>,
}

impl RequestPace {
    /// Admit a request unless the bucket is empty at `now`.
    fn admit(&mut self, now: Instant, rate: u32) -> bool {
        let interval = Duration::from_secs(1) / rate;
        let full_at = self.full_at.map_or(now, |at| at.max(now));
        if full_at.saturating_duration_since(now) > interval * (rate - 1) {
            return false;
        }
        self.full_at = Some(full_at + interval);
        true
    }
}

struct SocketFile {
    path: PathBuf,
    dev: u64,
    ino: u64,
}
impl Drop for SocketFile {
    fn drop(&mut self) {
        if let Ok(meta) = std::fs::symlink_metadata(&self.path)
            && meta.file_type().is_socket()
            && meta.dev() == self.dev
            && meta.ino() == self.ino
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Configuration captured before the daemon opens admission.
#[derive(Default)]
pub struct ServeOptions {
    /// Isolated test peer and public frame checks.
    #[cfg(test)]
    pub(crate) review_peer: Option<Arc<secret_review::Audit>>,
    /// The foreground daemon's helper implements `__shell-guard` as
    /// well as `__exec-gate`, including for model commands.
    pub guard_model_shells: bool,
    pub media_installer: Option<crate::MediaInstaller>,
    pub execution: Option<ExecutionConfig>,
    pub managed_omlx: Option<ManagedOmlxPlan>,
    pub managed_llama: Option<ManagedLlamaPlan>,
    pub service_id: Option<String>,
    pub on_ready: Option<ReadyCallback>,
    /// Read-only inventory for /model. Omit to let local clients use
    /// their own reader. A reader returning None means no catalog here.
    pub model_catalog: Option<crate::models::CatalogReader>,
    /// The saved settings the daemon started from. With a baseline, turns read
    /// the custom prompt and skill settings from the saved file when they
    /// start, and inspections report both applied revisions.
    pub settings: Option<SettingsBaseline>,
    /// Closes a client connection that sends nothing for this long, instead
    /// of after 60 seconds. Tests of clients that keep their connections
    /// open, such as the session RPC's keepalive, shorten it.
    #[doc(hidden)]
    pub client_idle_limit: Option<Duration>,
    /// Probes run this script instead of measuring.
    #[cfg(test)]
    pub(crate) probe_script: Option<Arc<crate::engine::ProbeScript>>,
    /// The automatic probe's idle window instead of ten minutes.
    #[cfg(test)]
    pub(crate) auto_probe_idle: Option<Duration>,
    /// How long busy chats may keep the engine from draining once a request
    /// waits for an inventory swap, instead of two minutes. The swap still
    /// waits two minutes for the requests in flight.
    #[cfg(test)]
    pub(crate) swap_wait: Option<Duration>,
    /// Model jobs download from this source instead of the catalog.
    #[cfg(test)]
    pub(crate) models: Option<crate::models::ModelEnvironment>,
}

/// When the daemon may start an automatic probe under `auto_probe =
/// "idle"`: once nothing has run for a whole window. Any turn, summary,
/// model request or engine transition starts the window again, and so
/// does each check of the receipt, so the host is read at most once per
/// window.
struct AutoProbeTimer {
    window: Duration,
    idle_since: tokio::time::Instant,
    tick: tokio::time::Interval,
    /// The last refusal said, so it is said once.
    refused: Option<String>,
}

impl AutoProbeTimer {
    fn new(window: Duration) -> Self {
        // Activity between ticks is seen at the next one, a few seconds
        // late at most in a ten-minute window.
        let period = (window / 20).clamp(Duration::from_millis(10), Duration::from_secs(5));
        let mut tick = tokio::time::interval(period);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        Self {
            window,
            idle_since: tokio::time::Instant::now(),
            tick,
            refused: None,
        }
    }

    fn busy(&mut self) {
        self.idle_since = tokio::time::Instant::now();
    }

    /// The window has passed with nothing running. It starts again, so a
    /// probe that is not due is asked about once per window.
    fn elapsed(&mut self) -> bool {
        if self.idle_since.elapsed() < self.window {
            return false;
        }
        self.busy();
        true
    }

    fn refused(&mut self, error: &ProtocolError) {
        if self.refused.as_deref() != Some(error.message.as_str()) {
            eprintln!(
                "quip: the automatic capacity probe did not start: {}",
                error.message
            );
            self.refused = Some(error.message.clone());
        }
    }
}

pub type ReadyCallback = Box<dyn FnOnce(&DaemonIdentity) -> Result<()> + Send>;

/// Runs with an identity-aware readiness hook before accepting clients.
pub async fn serve_with_options(
    paths: RuntimePaths,
    options: ServeOptions,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    serve_inner(paths, options, shutdown, || {}).await
}

/// Runs the persistent journal service with inference disabled.
pub async fn serve(paths: RuntimePaths, shutdown: impl Future<Output = ()>) -> Result<()> {
    serve_with_worker_start(paths, shutdown, || {}).await
}

/// Runs a daemon that owns accepted turns independently of attached clients.
pub async fn serve_with_executor(
    paths: RuntimePaths,
    config: ExecutionConfig,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    serve_with_options(
        paths,
        ServeOptions {
            execution: Some(config),
            ..ServeOptions::default()
        },
        shutdown,
    )
    .await
}

async fn serve_with_worker_start(
    paths: RuntimePaths,
    shutdown: impl Future<Output = ()>,
    worker_start: impl FnOnce() + Send + 'static,
) -> Result<()> {
    serve_inner(paths, ServeOptions::default(), shutdown, worker_start).await
}

async fn serve_inner(
    mut paths: RuntimePaths,
    mut options: ServeOptions,
    shutdown: impl Future<Output = ()>,
    worker_start: impl FnOnce() + Send + 'static,
) -> Result<()> {
    // Embedded clients may pass the same paths to both ends. A daemon
    // never inherits the client's prompt or resource filters.
    paths.launch = Arc::default();
    // Declared first, so the trace ends after everything below has stopped.
    let trace = crate::perf_trace::start("daemon");
    if let Some(error) = trace.error() {
        eprintln!("quip: {error}");
    }
    if [
        options.execution.is_some(),
        options.managed_omlx.is_some(),
        options.managed_llama.is_some(),
    ]
    .into_iter()
    .filter(|specified| *specified)
    .count()
        > 1
    {
        return Err(RuntimeError::State(
            "only one execution backend can be selected".into(),
        ));
    }
    let guard = Arc::new(StateGuard::acquire(&paths)?);
    let paths = guard.paths.clone();
    let socket_path = guard.paths.socket();
    let client_idle_limit = options.client_idle_limit;
    if let Ok(meta) = std::fs::symlink_metadata(&socket_path) {
        if !meta.file_type().is_socket() || meta.uid() != rustix::process::geteuid().as_raw() {
            return Err(RuntimeError::State(
                "socket path belongs to another resource".into(),
            ));
        }
        match tokio::time::timeout(
            Duration::from_millis(250),
            UnixStream::connect(&socket_path),
        )
        .await
        {
            Ok(Err(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) =>
            {
                std::fs::remove_file(&socket_path)?
            }
            _ => {
                return Err(RuntimeError::State(
                    "a live or unresponsive endpoint already occupies the socket".into(),
                ));
            }
        }
    }
    let service_id = options.service_id.clone();
    let startup_stamp = options
        .settings
        .as_ref()
        .and_then(SettingsBaseline::unmodified_stamp)
        .cloned();
    let migration_check = || {
        crate::service::migration_entry(&paths, service_id.as_deref(), startup_stamp.as_ref())
            .map_err(|error| RuntimeError::State(error.to_string()))
    };
    // State ownership excludes another daemon through the journal open.
    crate::environment_purge::check_journal_start(&paths)?;
    let migrating = migration_check()?;
    let identity = DaemonIdentity {
        instance_id: CommandId::new(),
        pid: std::process::id(),
        state_dir: std::fs::canonicalize(&paths.state)?,
        config_dir: std::fs::canonicalize(&paths.config)?,
        executable: std::fs::canonicalize(std::env::current_exe()?)?,
        service_id: options.service_id.take(),
    };
    let daemon = identity.instance_id;
    let mut lifecycle = Lifecycle::new(identity);
    let live_settings = options
        .settings
        .take()
        .map(|baseline| Arc::new(LiveSettings::new(baseline)));
    lifecycle.settings = live_settings.clone();
    let database = guard.paths.database();
    let blobs = Arc::new(
        BlobStore::open(guard.paths.state.join("blobs"))
            .map_err(|error| RuntimeError::State(error.to_string()))?,
    );
    let queue_blobs = blobs.clone();
    let worker_guard = guard.clone();
    let (sender, mut receiver) = mpsc::channel::<Job>(64);
    let journal = JournalHandle::new(sender);
    let commits = journal.2.clone();
    let (ready_tx, ready_rx) = oneshot::channel();
    let worker = std::thread::Builder::new()
        .name("quip-journal".into())
        .spawn(move || {
            // The worker owns the lock even if its async supervisor is aborted
            // or dropped. Declare this before the store so it drops last.
            let _guard = worker_guard;
            worker_start();
            let store = Store::open(&database).and_then(|mut store| {
                store.set_queue_blobs(queue_blobs);
                store.recover_interrupted(now_ms())?;
                Ok(store)
            });
            let mut store = match store {
                Ok(store) => {
                    commits.publish(&store);
                    let _ = ready_tx.send(Ok(()));
                    store
                }
                Err(error) => {
                    let _ = ready_tx.send(Err(store_error(error).message));
                    return;
                }
            };
            crate::journal::run_jobs(&mut store, &mut receiver, &commits);
        })?;

    // Join on orderly shutdown and errors. Cancellation may detach the thread,
    // but the worker retains the state lock until its store has closed.
    // Keep the engine, supervisor and shutdown futures out of every
    // caller's stack frame. One allocation covers the daemon's lifetime.
    let outcome = Box::pin(async {
        ready_rx
            .await
            .map_err(|_| RuntimeError::WorkerStopped)?
            .map_err(RuntimeError::State)?;
        let mut removal_recovery = crate::models::remove::Recovery::start(&paths).await?;
        let plan = options.managed_omlx.take().map(EnginePlan::Omlx)
            .or_else(|| options.managed_llama.take().map(EnginePlan::Llama));
        #[cfg_attr(not(test), allow(unused_mut))]
        let (mut engine, mut execution) = if migrating {
            if !migration_check()? {
                return Err(RuntimeError::State("service approval changed during startup".into()));
            }
            EngineController::initialize_with_policy(&paths, plan, options.execution.take(), true).await?
        } else {
            EngineController::initialize(&paths, plan, options.execution.take()).await?
        };
        #[cfg(test)]
        if let Some(script) = options.probe_script.take() {
            engine.script_probes(script);
        }
        let engine_routes = engine.routes();
        #[cfg(test)]
        if let (Some(wait), Some(routes)) = (options.swap_wait, &engine_routes) {
            routes.set_swap_wait(wait);
        }
        // A managed engine resolved its receipt when it launched, and does
        // again at each later launch; only an external endpoint applies one here.
        if let Some(config) = &mut execution {
            config.media_installer = options.media_installer;
            config.apply_capacity_receipt(&paths.state);
        }
        // `auto_probe = "idle"` is read from the settings the daemon
        // started with, as every other setting.
        let mut auto_probe = (engine.auto_probe_mode() == AutoProbe::Idle && engine_routes.is_some()).then(|| {
            #[cfg(test)]
            let window = options.auto_probe_idle.unwrap_or(crate::capacity::auto_probe::AUTO_PROBE_IDLE);
            #[cfg(not(test))]
            let window = crate::capacity::auto_probe::AUTO_PROBE_IDLE;
            AutoProbeTimer::new(window)
        });
        let mut gpu_watch = engine.gpu_watch();
        let mut engine = Some(engine);
        let mut engine_change: Option<EngineChange> = None;
        let mut probe: Option<ProbeHandle> = None;
        // `quip engine stop` requests that arrived during a probe or an
        // inventory swap, which run once it has ended.
        let mut held_stops: VecDeque<(EngineControl, EngineCommand)> = VecDeque::new();
        let inspector = Arc::new(crate::prompt_inspection::Inspector::new(execution.as_ref(), engine_routes.clone()));
        let display_profile = execution.as_ref().map(|config| Arc::new(config.daemon_display(live_settings.clone())));
        let foreign_imports = crate::interchange::ForeignServices::new(
            execution.as_ref().map(|config| config.import_destination(live_settings.clone())),
            crate::EnvironmentStore::open(&paths.state).ok(),
        );
        let mut supervisor = execution.map(|config| Supervisor::new(config, &paths, journal.clone(), live_settings, options.guard_model_shells)).transpose()?;
        // Inventories list what the supervisor's turns offer.
        let turns = supervisor.as_ref().map(Supervisor::turn_resources);
        if let Some(supervisor) = &mut supervisor {
            supervisor.recover_agents().await?;
            supervisor.recover_jobs().await?;
            supervisor.recover_goals().await?;
        }
        let agent_signal = supervisor.as_ref().map(Supervisor::agent_signal);
        let tool_signal = supervisor.as_ref().map(Supervisor::tool_signal);
        let blob_admission = Arc::new(tokio::sync::Semaphore::new(4));
        // Imported histories can retain a large mapping across journal jobs.
        let stats_admission = Arc::new(tokio::sync::Semaphore::new(2));
        let staging = crate::transfer::prepare_staging(&paths.state)?;
        #[cfg(test)]
        let mut model_environment = options
            .models
            .take()
            .unwrap_or_else(ModelEnvironment::system);
        #[cfg(not(test))]
        let mut model_environment = ModelEnvironment::system();
        model_environment.catalog = options.model_catalog;
        let models = ModelService::start(&paths, model_environment).await;
        // Models installed while the engine runs join it (design section 7.3).
        let mut inventory = InventoryWatch::new(models.installs(), engine_routes.clone());
        let (estimate_sender, mut estimates) = mpsc::channel::<EstimateRequest>(8);
        let (control_sender, mut controls) = mpsc::channel::<Control>(64);
        let (lifecycle_sender, mut lifecycle_controls) = mpsc::channel::<LifecycleControl>(16);
        let (engine_sender, mut engine_controls) = mpsc::channel::<EngineControl>(16);
        let admission = lifecycle.admission.clone();
        // Only an installed daemon with an executor needs process witnesses.
        // Both socket roles must point at this daemon's single pairing table.
        #[cfg(all(feature = "native-secrets", not(test)))]
        let review_pairs = (service_id.is_some() && supervisor.is_some() && !paths.is_remote())
            .then(|| Arc::new(secret_review::installed::Pairings::default()));
        // Stale project trust grants go before the socket accepts anyone, so
        // the serve loop starts as soon as it does.
        let resources = crate::resources::SessionResources::new(&paths, turns);
        resources.trust().collect_garbage(&journal).await;
        let listener = UnixListener::bind(&socket_path)?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;
        let meta = std::fs::symlink_metadata(&socket_path)?;
        let _socket_file = SocketFile {
            path: socket_path,
            dev: meta.dev(),
            ino: meta.ino(),
        };
        if let Some(on_ready) = options.on_ready.take() { on_ready(&lifecycle.status().identity)?; }
        // Gent resolves a chat title through this socket during registration.
        if let Some(supervisor) = &mut supervisor {
            supervisor.start_chat_discovery();
        }
        let ephemeral_chats = supervisor.as_ref()
            .map(|supervisor| supervisor.ephemeral_chats.clone()).unwrap_or_default();
        lifecycle.ephemeral_chats = ephemeral_chats.clone();
        let mut clients = JoinSet::new();
        let mut tool_reap = tokio::time::interval(Duration::from_secs(1));
        tool_reap.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut settings_watch = tokio::time::interval(Duration::from_millis(500));
        settings_watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut handoff = handoff::UpdateHandoff::default();
        tokio::pin!(shutdown);
        let loop_result = loop {
            lifecycle.advance(&journal, supervisor.as_ref()).await;
            if let Some(routes) = &engine_routes {
                routes.set_owners(supervisor.as_ref().map_or(0, Supervisor::engine_owners));
            }
            // What waits for the engine, by priority (design section 7.9).
            let waiting = inventory.waiting(engine.as_ref(), &paths, !held_stops.is_empty(), admission.is_open()).await;
            match transitions::next(waiting) {
                Some(Transition::EngineStop) => {
                    let (control, command) = held_stops.pop_front().expect("held engine stop");
                    if admission.is_open() {
                        engine_change = Some(engine_command(engine.take().expect("engine controller"), &paths, control, command));
                    } else {
                        let _ = control.reply.send(Err(protocol(ErrorCode::Busy, SHUTDOWN_ADMISSION_CLOSED)));
                    }
                    continue;
                }
                Some(Transition::EngineStart) => {
                    engine_change = Some(relaunch(engine.take().expect("engine controller"), &paths));
                }
                // Pending explicit changes (notably removal of a model
                // waiting to be added) run before a background swap.
                Some(Transition::Inventory) if engine_controls.is_empty() && lifecycle_controls.is_empty() => {
                    engine_change = Some(swap_inventory(engine.take().expect("engine controller"), &paths));
                }
                _ => {}
            }
            let recheck = handoff.check(&paths, &lifecycle, supervisor.as_ref(), engine_change.is_some());
            let schedule = admission.is_open() && recheck.is_none();
            let goal_deadline = if schedule {
                supervisor.as_ref().and_then(Supervisor::goal_deadline)
            } else {
                None
            };
            let agent_deadline = if schedule {
                supervisor.as_ref().and_then(Supervisor::agent_deadline)
            } else {
                None
            };
            let monitor_engine = engine.as_ref().is_some_and(EngineController::has_process);
            if let Some(timer) = &mut auto_probe
                && (engine_change.is_some()
                    || probe.is_some()
                    || waiting.swap_pending
                    || engine_routes.as_ref().is_some_and(|routes| !routes.is_idle()))
            {
                timer.busy();
            }
            tokio::select! {
                () = &mut shutdown => break Ok(()),
                () = async { tokio::time::sleep_until(recheck.expect("update handoff")).await },
                    if recheck.is_some() => {},
                Some(control) = lifecycle_controls.recv() => {
                    // One attempt per boundary. Prepare takes over admission
                    // itself and refusal or abort must let work resume.
                    if !matches!(control.command, LifecycleCommand::Inspect) {
                        handoff.release(supervisor.as_ref());
                    }
                    // An update waits for the engine through the ordinary
                    // ticketed refusal. Neither Prepare nor its matching
                    // Abort should stop a probe or an inventory swap.
                    let preempt = engine_change.is_some() && lifecycle.can_preempt(&control.command);
                    if let LifecycleCommand::Prepare { ticket } = &control.command
                        && !ticket.force
                        && preempt
                        && engine_routes.as_deref().is_some_and(EngineRoutes::stop_would_interrupt)
                    {
                        let _ = control.reply.send(Err(protocol(ErrorCode::Busy, "the engine has active or queued inference")));
                        continue;
                    }
                    let stopping = match &control.command {
                        LifecycleCommand::Prepare { ticket } => {
                            ticket.force || !supervisor.as_ref().is_some_and(Supervisor::has_owners)
                        }
                        _ => false,
                    };
                    let preempted = preempt
                        .then(|| transitions::preempt(probe.as_ref(), engine_routes.as_deref(), if stopping { ProbeStop::Daemon } else { ProbeStop::Cancel }))
                        .flatten();
                    if let Some(busy) = preempted {
                        let Some((mut controller, end)) = bounded_change(&mut engine_change).await else {
                            let _ = control.reply.send(Err(protocol(ErrorCode::Busy, busy)));
                            continue;
                        };
                        let reply = settle_change(&mut controller, end, &mut probe);
                        engine = Some(controller);
                        if let Some((control, result)) = reply {
                            let _ = control.reply.send(result.map(ServerResult::Engine));
                        }
                        if let Some(supervisor) = &mut supervisor {
                            supervisor.notify_agent_scheduler();
                            if let Err(error) = supervisor.wake_engine_goals().await {
                                break Err(error);
                            }
                        }
                    }
                    if preempt && engine_change.is_some() {
                        let _ = control.reply.send(Err(protocol(ErrorCode::Busy, "an engine transition is in progress")));
                        continue;
                    }
                    let process = engine.as_mut().and_then(EngineController::process);
                    if let Some(written) = lifecycle.handle(control, &journal, supervisor.as_ref(), process, engine_change.is_some()).await {
                        // Receipt persistence already happened. A bounded response
                        // write barrier lets the controller observe Commit first.
                        let _ = tokio::time::timeout(Duration::from_secs(31), written).await;
                        break Ok(());
                    }
                },
                Some(control) = engine_controls.recv() => {
                    if control.request == EngineRequest::Monitor && control.reply.is_closed() {
                        continue;
                    }
                    if let EngineRequest::Engine(command @ EngineCommand::Stop { force }) = control.request
                        && engine_change.is_some()
                    {
                        match hold_engine_stop(force, engine_routes.as_deref(), probe.as_ref()) {
                            Err(error) => {
                                let _ = control.reply.send(Err(error));
                                continue;
                            }
                            Ok(true) => {
                                held_stops.push_back((control, command));
                                continue;
                            }
                            Ok(false) => {}
                        }
                    }
                    if let Some(handle) = &probe {
                        // A probe answers from its progress; `quip engine
                        // stop` ends it first and then inhibits the engine.
                        // Its status reads the chats it affects off this
                        // loop, which polls the probe and its watchdog.
                        if control.request == EngineRequest::Capacity(CapacityCommand::Status) {
                            let status = handle.capacity_status();
                            match &supervisor {
                                Some(supervisor) => supervisor.answer_capacity_status(status, control.reply),
                                None => {
                                    let _ = control.reply.send(Ok(ServerResult::Capacity(Box::new(status))));
                                }
                            }
                            continue;
                        }
                        let reply = match &control.request {
                            EngineRequest::Monitor | EngineRequest::Engine(EngineCommand::Status) => Ok(ServerResult::Engine(handle.engine_status(engine_routes.as_deref()))),
                            EngineRequest::Capacity(CapacityCommand::Status) => {
                                Ok(ServerResult::Capacity(Box::new(handle.capacity_status())))
                            }
                            // One probe runs at a time. The refusal names it,
                            // so a client asking for something else, such as
                            // a dry run, does not take it for its own.
                            EngineRequest::Capacity(CapacityCommand::Start(_) | CapacityCommand::ProbeModel { .. } | CapacityCommand::ProbeSavedGpus { .. } | CapacityCommand::ProbePlan { .. } | CapacityCommand::ProbeAutomaticMac { .. } | CapacityCommand::FullContext { .. } | CapacityCommand::Overlap { .. } | CapacityCommand::ApplyPlan { .. } | CapacityCommand::Apply(_)) => {
                                Err(handle.busy())
                            }
                            EngineRequest::Capacity(CapacityCommand::CancelObserved { run_id })
                                if !handle.observed_run(run_id) =>
                            {
                                Err(protocol(ErrorCode::Conflict, "The displayed probe has ended. Check /probe status before cancelling another run."))
                            }
                            EngineRequest::Capacity(CapacityCommand::CancelRun { model, run_id })
                                if !handle.matches_run(model, run_id) =>
                            {
                                Err(protocol(ErrorCode::Conflict, "The displayed probe has ended. Check /probe status before cancelling another run."))
                            }
                            EngineRequest::Capacity(CapacityCommand::Cancel | CapacityCommand::CancelRun { .. } | CapacityCommand::CancelObserved { .. }) => {
                                handle.stop(ProbeStop::Cancel);
                                Ok(ServerResult::Capacity(Box::new(handle.capacity_status())))
                            }
                            EngineRequest::Engine(_) | EngineRequest::Remove { .. } => Err(handle.busy()),
                        };
                        let _ = control.reply.send(reply);
                        continue;
                    }
                    if engine_change.is_some() {
                        let reply = match control.request {
                            EngineRequest::Monitor => engine_routes
                                .as_deref()
                                .and_then(EngineRoutes::switching_monitor_status)
                                .map(ServerResult::Engine),
                            EngineRequest::Engine(EngineCommand::Status) => engine_routes
                                .as_deref()
                                .and_then(EngineRoutes::switching_gpu_status)
                                .map(ServerResult::Engine),
                            _ => None,
                        };
                        let _ = control.reply.send(reply.ok_or_else(|| protocol(ErrorCode::Busy, "an engine transition is in progress")));
                        continue;
                    }
                    let command = match control.request.clone() {
                        EngineRequest::Monitor => {
                            let status = engine.as_ref().expect("engine controller").monitor();
                            let _ = control.reply.send(Ok(ServerResult::Engine(status)));
                            continue;
                        }
                        EngineRequest::Engine(command) => command,
                        EngineRequest::Remove { model, action } => {
                            let result = if admission.is_open() {
                                engine.as_mut().expect("engine controller")
                                    .remove_model(&paths, &models, supervisor.as_mut(), &model, action).await
                            } else {
                                Err(protocol(ErrorCode::Busy, SHUTDOWN_ADMISSION_CLOSED))
                            };
                            let _ = control.reply.send(result);
                            continue;
                        }
                        EngineRequest::Capacity(CapacityCommand::CancelRun { .. } | CapacityCommand::CancelObserved { .. }) => {
                            let _ = control.reply.send(Err(protocol(ErrorCode::Conflict, "The displayed probe has ended.")));
                            continue;
                        }
                        EngineRequest::Capacity(request @ (CapacityCommand::Status | CapacityCommand::Cancel)) => {
                            let status = engine.as_ref().expect("engine controller").capacity_status(&paths);
                            // A client plans a probe from the chats it would
                            // affect; only a daemon-owned engine is probed.
                            if request == CapacityCommand::Status
                                && status.current.is_some()
                                && let Some(supervisor) = &supervisor
                            {
                                supervisor.answer_capacity_status(status, control.reply);
                            } else {
                                let _ = control.reply.send(Ok(ServerResult::Capacity(Box::new(status))));
                            }
                            continue;
                        }
                        EngineRequest::Capacity(command @ (CapacityCommand::Start(_) | CapacityCommand::ProbeModel { .. } | CapacityCommand::ProbeSavedGpus { .. } | CapacityCommand::ProbePlan { .. } | CapacityCommand::ProbeAutomaticMac { .. } | CapacityCommand::FullContext { .. } | CapacityCommand::Overlap { .. } | CapacityCommand::ApplyPlan { .. } | CapacityCommand::Apply(_))) => {
                            if !admission.is_open() {
                                let _ = control.reply.send(Err(protocol(ErrorCode::Busy, SHUTDOWN_ADMISSION_CLOSED)));
                                continue;
                            }
                            let controller = engine.take().expect("engine controller");
                            let begun = match command {
                                CapacityCommand::ApplyPlan { revision, digest, model, rows, start, wait_seconds } => {
                                    let stamp = crate::SettingsStamp { revision, digest };
                                    controller.begin_plan_change(&paths, stamp, model, rows, start, wait_seconds).await
                                }
                                CapacityCommand::Apply(request) => controller.begin_apply(&paths, request).await,
                                CapacityCommand::Start(request) => controller.begin_probe(&paths, request).await,
                                CapacityCommand::ProbeModel { model, request } => {
                                    controller.begin_model_probe(&paths, model, request).await
                                }
                                CapacityCommand::ProbeSavedGpus { revision, digest } => {
                                    controller.begin_saved_gpu_probe(&paths, crate::SettingsStamp { revision, digest }).await
                                }
                                CapacityCommand::ProbePlan { revision, digest, model, sequences, window_tokens } => {
                                    let saved = crate::SettingsStamp { revision, digest };
                                    controller.begin_plan_probe(&paths, saved, model, Some((sequences, window_tokens))).await
                                }
                                CapacityCommand::ProbeAutomaticMac { revision, digest, model } => {
                                    let saved = crate::SettingsStamp { revision, digest };
                                    controller.begin_plan_probe(&paths, saved, model, None).await
                                }
                                CapacityCommand::Overlap { start, wait_seconds } => {
                                    controller.begin_overlap(&paths, start, wait_seconds).await
                                }
                                CapacityCommand::FullContext { start, wait_seconds } => {
                                    let request = CapacityProbeRequest {
                                        start,
                                        wait_seconds,
                                        full_context: true,
                                        dry_run: true,
                                        ..Default::default()
                                    };
                                    controller.begin_probe(&paths, request).await
                                }
                                CapacityCommand::Status | CapacityCommand::Cancel | CapacityCommand::CancelRun { .. } | CapacityCommand::CancelObserved { .. } => unreachable!("matched above"),
                            };
                            match begun {
                                Ok((handle, transition)) => {
                                    let _ = control.reply.send(Ok(ServerResult::Capacity(Box::new(handle.capacity_status()))));
                                    probe = Some(handle);
                                    engine_change = Some(Box::pin(async move {
                                        let (controller, end) = transition.await;
                                        (controller, ChangeEnd::Probe(end))
                                    }));
                                }
                                Err(refused) => {
                                    let (controller, error) = *refused;
                                    engine = Some(controller);
                                    let _ = control.reply.send(Err(error));
                                }
                            }
                            continue;
                        }
                    };
                    if command == EngineCommand::Status {
                        let result = engine.as_mut().expect("engine controller").command(&paths, command).await;
                        let _ = control.reply.send(result.map(ServerResult::Engine));
                        continue;
                    }
                    if !admission.is_open() {
                        let _ = control.reply.send(Err(protocol(ErrorCode::Busy, SHUTDOWN_ADMISSION_CLOSED)));
                        continue;
                    }
                    let controller = engine.take().expect("engine controller");
                    engine_change = Some(engine_command(controller, &paths, control, command));
                },
                (mut controller, end) = async {
                    engine_change.as_mut().expect("engine transition").await
                }, if engine_change.is_some() => {
                    engine_change = None;
                    let reply = settle_change(&mut controller, end, &mut probe);
                    engine = Some(controller);
                    if let Some(supervisor) = &mut supervisor {
                        supervisor.notify_agent_scheduler();
                        if let Err(error) = supervisor.wake_engine_goals().await {
                            if let Some((control, _)) = reply {
                                let _ = control.reply.send(Err(protocol(ErrorCode::Internal, error.to_string())));
                            }
                            continue;
                        }
                    }
                    if let Some((control, result)) = reply {
                        let _ = control.reply.send(result.map(ServerResult::Engine));
                    }
                },
                result = async {
                    engine.as_mut().and_then(EngineController::process)
                        .expect("configured managed engine").wait_for_exit().await
                }, if monitor_engine => {
                    if let Err(error) = result { break Err(error); }
                    engine.as_mut().expect("engine controller").exited();
                },
                _ = async { auto_probe.as_mut().expect("automatic probe timer").tick.tick().await },
                    if auto_probe.is_some() && engine_change.is_none() && schedule => {
                    let timer = auto_probe.as_mut().expect("automatic probe timer");
                    if !timer.elapsed() { continue; }
                    let automatic = transitions::Waiting { automatic_probe: true, ..waiting };
                    if transitions::next(automatic) != Some(Transition::AutomaticProbe) { continue; }
                    let Some(controller) = engine.take() else { continue };
                    if controller.auto_probe_due(&paths).await.is_err() {
                        engine = Some(controller);
                        continue;
                    }
                    match controller.begin_auto_probe(&paths).await {
                        Ok((handle, transition)) => {
                            eprintln!("quip: this host's capacity is not measured; the daemon was idle, so it started a capacity probe (auto_probe = \"idle\")");
                            probe = Some(handle);
                            engine_change = Some(Box::pin(async move {
                                let (controller, end) = transition.await;
                                (controller, ChangeEnd::Probe(end))
                            }));
                        }
                        Err(refused) => {
                            let (controller, error) = *refused;
                            engine = Some(controller);
                            timer.refused(&error);
                        }
                    }
                },
                () = admission.changed() => {},
                () = inventory.changed() => {},
                () = async { gpu_watch.as_mut().expect("GPU watcher").changed().await },
                    if gpu_watch.is_some() => {},
                () = removal_recovery.wait(), if admission.is_open() && engine_change.is_none() => {
                    if let Err(error) = removal_recovery.attempt(&paths).await {
                        break Err(error);
                    }
                },
                () = async { agent_signal.as_ref().expect("enabled supervisor").notified().await },
                    if agent_signal.is_some() && schedule => {
                    if !admission.is_open() { continue; }
                    if let Err(error) = supervisor.as_mut().expect("enabled supervisor").schedule_agents().await {
                        break Err(error);
                    }
                },
                () = goals::wait_for_deadline(agent_deadline), if agent_deadline.is_some() => {
                    if !admission.is_open() { continue; }
                    if let Err(error) = supervisor.as_mut().expect("scheduled supervisor").schedule_agents().await {
                        break Err(error);
                    }
                },
                () = goals::wait_for_deadline(goal_deadline), if goal_deadline.is_some() => {
                    if !admission.is_open() { continue; }
                    if let Err(error) = supervisor.as_mut().expect("scheduled supervisor").schedule_goals().await {
                        break Err(error);
                    }
                },
                Some((parent, reply)) = estimates.recv(), if supervisor.is_some() => {
                    if !reply.is_closed()
                        && let Some(estimate) = supervisor.as_ref().and_then(|s| s.agent_estimate(parent))
                    {
                        let _ = reply.send(Box::pin(estimate));
                    }
                },
                Some(control) = controls.recv(), if supervisor.is_some() => {
                    let may_drain = matches!(control.action, ClientAction::CancelTurn(_) | ClientAction::CancelFirstShell(_) | ClientAction::CancelScheduledRetry { .. } | ClientAction::GetMcpStatus | ClientAction::GetExtensionStatus | ClientAction::GetChatModels { .. } | ClientAction::ListChatModels)
                        || matches!(&control.action, ClientAction::BranchSummary(action)
                            if !matches!(action.as_ref(), BranchSummaryAction::Start(_)))
                        || matches!(&control.action, ClientAction::UserShell(action) if !matches!(action.as_ref(), UserShellAction::Start(_)))
                        || matches!(&control.action, ClientAction::Compact(action)
                            if !matches!(action.as_ref(), CompactionAction::Start(_)))
                        // A view that starts no connect still answers while the daemon stops.
                        || matches!(&control.action, ClientAction::Mcp(request)
                            if matches!(request.action, McpSessionAction::View { connect: false, .. }));
                    if !admission.is_open() && !may_drain {
                        let _ = control.reply.send(Err(protocol(ErrorCode::Busy, SHUTDOWN_ADMISSION_CLOSED)));
                    } else if let Some(supervisor) = &mut supervisor
                        && let Err(error) = control.caller.clone().scope(|| supervisor.handle(control)).await {
                        break Err(error);
                    }
                },
                Some(completion) = async { supervisor.as_mut().expect("enabled supervisor").next_completion().await },
                    if supervisor.as_ref().is_some_and(Supervisor::has_tasks) => {
                        if let Err(error) = supervisor.as_mut().expect("enabled supervisor").finished(completion).await { break Err(error); }
                    },
                _ = tool_reap.tick(), if supervisor.as_ref().is_some_and(Supervisor::has_tool_sessions) => {
                    supervisor.as_mut().expect("enabled supervisor").reap_tool_sessions();
                },
                // A turn added a chat to a tool table: the guard above is
                // evaluated again, so the tick runs while that chat has one.
                () = async { tool_signal.as_ref().expect("enabled supervisor").notified().await },
                    if tool_signal.is_some() => {},
                // A scheduler held a turn back, or goal work waits for a
                // permission: wake them once the settings read again or
                // change.
                _ = settings_watch.tick(), if supervisor.as_ref().is_some_and(Supervisor::watching_settings) => {
                    if let Err(error) = supervisor.as_mut().expect("enabled supervisor").watch_settings().await {
                        break Err(error);
                    }
                },
                Some(_) = clients.join_next(), if !clients.is_empty() => {},
                accepted = listener.accept(), if clients.len() < 64 => {
                    let (stream, _) = match accepted { Ok(accepted) => accepted, Err(error) => break Err(error.into()) };
                    let services = ConnectionServices {
                        #[cfg(test)]
                        review_peer: options.review_peer.clone(),
                        #[cfg(all(feature = "native-secrets", not(test)))]
                        review_pairs: review_pairs.clone(),
                        resources: resources.clone(),
                        ephemeral_chats: ephemeral_chats.clone(),
                        journal: journal.clone(),
                        display_profile: display_profile.clone(),
                        inspector: inspector.clone(),
                        estimates: supervisor.as_ref().map(|_| estimate_sender.clone()),
                        control: supervisor.as_ref().map(|_| control_sender.clone()),
                        previews: supervisor.as_ref().map(|supervisor| supervisor.previews.clone()),
                        settings_hold: supervisor.as_ref().map(Supervisor::settings_hold),
                        mail_views: supervisor.as_ref().map(|s| (daemon, s.mail_views())),
                        blobs: blobs.clone(),
                        blob_admission: blob_admission.clone(),
                        stats_admission: stats_admission.clone(),
                        admission: admission.clone(),
                        lifecycle: lifecycle_sender.clone(),
                        engine: engine_sender.clone(),
                        idle_limit: client_idle_limit,
                        transfer: TransferServices {
                            database: paths.database(),
                            state: paths.state.clone(),
                            staging: staging.clone(),
                            journal: journal.clone(),
                            blobs: blobs.clone(),
                            ephemeral: ephemeral_chats.clone(),
                            permits: blob_admission.clone(),
                            foreign: foreign_imports.clone(),
                        },
                        state: paths.state.clone(),
                        models: models.clone(),
                    };
                    clients.spawn(async move {
                        let _ = crate::perf_trace::daemon::connection(|| connection(stream, services)).await;
                    });
                }
            }
        };
        // An inventory swap launches nothing once the daemon stops, before
        // its turns end and let the engine drain.
        transitions::preempt(None, engine_routes.as_deref(), ProbeStop::Daemon);
        clients.abort_all();
        while clients.join_next().await.is_some() {}
        // A running model download checkpoints its partial files and stays
        // queued for the next start. It stops beside the agents and the
        // engine, so its wait never delays their orderly stop past the
        // service manager's exit timeout.
        let (_, stopped) = tokio::join!(models.shutdown(), async {
            if let Some(supervisor) = &mut supervisor { supervisor.shutdown(&mut controls).await?; }
            if let Some(handle) = &probe {
                handle.stop(ProbeStop::Daemon);
            }
            if probe.is_some() {
                // A probe that does not end in time is recovered at the next
                // start from its record.
                if let Some((controller, _)) = bounded_change(&mut engine_change).await {
                    engine = Some(controller);
                }
            } else if let Some(change) = engine_change {
                let (controller, _) = change.await;
                engine = Some(controller);
            }
            if let Some(engine) = engine.as_mut().and_then(EngineController::process) {
                let result = match lifecycle.take_engine_shutdown() {
                    Some(permit) => engine.stop_prepared(permit).await,
                    None => engine.stop(true).await,
                };
                result.map_err(|error| RuntimeError::State(format!("managed engine shutdown: {error}")))?;
            }
            Ok::<(), RuntimeError>(())
        });
        stopped?;
        loop_result
    })
    .await;
    drop(journal);
    tokio::task::spawn_blocking(move || worker.join())
        .await
        .map_err(|_| RuntimeError::WorkerStopped)?
        .map_err(|_| RuntimeError::WorkerStopped)?;
    if let Err(error) = &outcome {
        lifecycle.failed(error);
    }
    if outcome.is_ok() {
        lifecycle.stopped()?;
    }
    // Both journal and async owners retain the lock until receipt persistence.
    drop(guard);
    outcome
}

struct ConnectionServices {
    #[cfg(test)]
    review_peer: Option<Arc<secret_review::Audit>>,
    #[cfg(all(feature = "native-secrets", not(test)))]
    review_pairs: Option<Arc<secret_review::installed::Pairings>>,
    inspector: Arc<crate::prompt_inspection::Inspector>,
    resources: crate::resources::SessionResources,
    ephemeral_chats: EphemeralChats,
    journal: JournalHandle,
    display_profile: Option<Arc<crate::execution::DaemonDisplay>>,
    control: Option<mpsc::Sender<Control>>,
    previews: Option<LivePreviews>,
    settings_hold: Option<goals::SettingsHold>,
    estimates: Option<mpsc::Sender<EstimateRequest>>,
    mail_views: Option<(CommandId, crate::execution::MailViews)>,
    blobs: Arc<BlobStore>,
    blob_admission: Arc<tokio::sync::Semaphore>,
    stats_admission: Arc<tokio::sync::Semaphore>,
    admission: Admission,
    lifecycle: mpsc::Sender<LifecycleControl>,
    engine: mpsc::Sender<EngineControl>,
    /// Replaces the 60-second idle limit, for tests.
    idle_limit: Option<Duration>,
    transfer: TransferServices,
    /// The canonical state directory, whose snapshot files commands name.
    state: PathBuf,
    models: ModelService,
}

/// Resolves when the client closes its end of the connection. Bytes from a
/// later request stay buffered for the next frame read.
async fn hung_up(stream: &mut BufReader<UnixStream>) {
    match stream.fill_buf().await {
        Ok([]) | Err(_) => {}
        Ok(_) => std::future::pending().await,
    }
}

/// The last queued page can outlive the reader. Dropping a discarded
/// import mapping can free many keys. Move that work and the admission
/// slot to the blocking pool instead of tying up the sole journal thread.
struct StatsPage {
    runtime: tokio::runtime::Handle,
    result: Option<(
        quip_store::SessionStatsScan,
        tokio::sync::OwnedSemaphorePermit,
    )>,
}

impl Drop for StatsPage {
    fn drop(&mut self) {
        if let Some(result) = self.result.take()
            && result.0.has_sources()
        {
            self.runtime.spawn_blocking(move || drop(result));
        }
    }
}

/// Yield the journal to other clients between pages. The connection owns
/// the scan, so a disconnect cancels the remaining journal reads.
async fn session_stats(
    journal: &JournalHandle,
    session_id: SessionId,
    aggregate_only: bool,
    blobs: &Arc<BlobStore>,
    scans: &Arc<tokio::sync::Semaphore>,
    admission: &Arc<tokio::sync::Semaphore>,
) -> std::result::Result<ServerResult, ProtocolError> {
    // The permit travels with the mapping, even if a client disconnects
    // with a job still queued. Leave blob permits free until the final read.
    let slot = scans
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| protocol(ErrorCode::Busy, "daemon is shutting down"))?;
    let (mut scan, mut slot) = journal
        .call(move |store| Ok((store.begin_session_stats(session_id)?, slot)))
        .await
        .map_err(store_error)?;
    while scan.has_more() {
        let runtime = tokio::runtime::Handle::current();
        let mut page = journal
            .call(move |store| {
                Ok(StatsPage {
                    runtime,
                    result: Some((scan.advance_interactive(store)?, slot)),
                })
            })
            .await
            .map_err(store_error)?;
        (scan, slot) = page.result.take().expect("completed statistics page");
    }
    let mut stats = if scan.has_sources() {
        let permit = admission
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| protocol(ErrorCode::Busy, "daemon is shutting down"))?;
        let blobs = blobs.clone();
        let owner = journal.clone();
        read_stats_sources(move |cancelled| {
            let (_slot, _permit, _owner) = (slot, permit, owner);
            scan.finish_with_cancel(&blobs, cancelled)
        })
        .await?
    } else {
        scan.finish(blobs).map_err(store_error)?
    };
    if aggregate_only {
        stats.by_model.clear();
    }
    Ok(ServerResult::SessionStats(stats))
}

/// Dropping a join handle cannot stop a running blocking task. Let the
/// reader own the reply channel so a disconnect also stops the source
/// scan at its next cancellation check, with both permits still held.
async fn read_stats_sources(
    read: impl FnOnce(&dyn Fn() -> bool) -> quip_store::Result<SessionStats> + Send + 'static,
) -> std::result::Result<SessionStats, ProtocolError> {
    let (reply, result) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let stats = read(&|| reply.is_closed());
        let _ = reply.send(stats);
    });
    result
        .await
        .map_err(|_| protocol(ErrorCode::Internal, "could not count imported messages"))?
        .map_err(store_error)
}

type AnonymousStats = std::result::Result<(Branch, SessionStats), ProtocolError>;

/// The owner has a private in-memory journal with no imported sources.
/// Never hold a shared scan or blob permit while the connection is busy
/// answering a foreground request. Only one page can be in its queue.
async fn anonymous_stats(
    journal: JournalHandle,
    session_id: SessionId,
    blobs: Arc<BlobStore>,
) -> AnonymousStats {
    let (branch, mut scan) = journal
        .call(move |store| {
            // Capture the branch head with the scan's upper ordinal so later
            // replies can extend the count exactly once.
            let branch = store.get_branch(store.get_session(session_id)?.active_branch)?;
            Ok((branch, store.begin_session_stats(session_id)?))
        })
        .await
        .map_err(store_error)?;
    if scan.has_sources() {
        return Err(protocol(
            ErrorCode::Internal,
            "unexpected anonymous import source",
        ));
    }
    while scan.has_more() {
        scan = journal
            .call(move |store| scan.advance_interactive(store))
            .await
            .map_err(store_error)?;
    }
    Ok((branch, scan.finish(&blobs).map_err(store_error)?))
}

/// One count per anonymous owner. No second binding, spawned task or
/// separate socket. Dropping this on disconnect or rebind stops the scan.
#[derive(Default)]
enum AnonymousCount {
    #[default]
    Idle,
    Counting(Pin<Box<dyn Future<Output = AnonymousStats> + Send>>),
    Ready(Box<AnonymousStats>),
}

impl AnonymousCount {
    async fn read_frame(
        &mut self,
        stream: &mut (impl tokio::io::AsyncBufRead + Unpin),
    ) -> Result<Option<Vec<u8>>> {
        // Keep one frame future even if the scan finishes between bytes.
        // Recreating it would lose the prefix it already consumed.
        let frame = framing::read_frame(stream);
        tokio::pin!(frame);
        if let Self::Counting(count) = self {
            tokio::select! {
                result = &mut frame => return result,
                result = count => *self = Self::Ready(Box::new(result)),
            }
        }
        frame.await
    }

    async fn poll(
        &mut self,
        journal: &JournalHandle,
        session_id: SessionId,
        blobs: &Arc<BlobStore>,
    ) -> std::result::Result<ServerResult, ProtocolError> {
        let session = journal
            .call(move |store| store.get_session(session_id))
            .await
            .map_err(store_error)?;
        if matches!(self, Self::Idle) {
            *self = Self::Counting(Box::pin(anonymous_stats(
                journal.clone(),
                session_id,
                blobs.clone(),
            )));
        }
        if let Self::Ready(stats) = self {
            let reply = ServerResult::AnonymousSession {
                session,
                stats: stats.clone(),
            };
            *self = Self::Idle;
            Ok(reply)
        } else {
            Ok(ServerResult::Session(session))
        }
    }
}

async fn engine_request(
    engine: &mpsc::Sender<EngineControl>,
    request: EngineRequest,
) -> Result<std::result::Result<ServerResult, ProtocolError>> {
    let (reply, response) = oneshot::channel();
    match engine.try_send(EngineControl { request, reply }) {
        Ok(()) => response.await.map_err(|_| RuntimeError::WorkerStopped),
        Err(_) => Ok(Err(protocol(
            ErrorCode::Busy,
            "engine control queue is full or closing",
        ))),
    }
}

async fn connection(stream: UnixStream, services: ConnectionServices) -> Result<()> {
    let ConnectionServices {
        #[cfg(test)]
            review_peer: audit,
        #[cfg(all(feature = "native-secrets", not(test)))]
        review_pairs,
        inspector,
        mut resources,
        ephemeral_chats,
        journal: durable,
        display_profile,
        control,
        previews: durable_previews,
        settings_hold,
        mail_views,
        estimates,
        blobs: durable_blobs,
        blob_admission,
        stats_admission,
        admission,
        lifecycle,
        engine,
        idle_limit,
        transfer: transfer_services,
        state,
        models,
    } = services;
    let (daemon, mail_views) = mail_views.unzip();
    let peer = stream.peer_cred()?;
    let pid = peer.pid();
    let tool_connection = quip_tools::is_tool_process(pid);
    let mut offered = None;
    let mut media_offer = None;
    if peer.uid() != rustix::process::geteuid().as_raw() {
        return Err(RuntimeError::ForeignPeer);
    }
    let gent = mail_views
        .as_ref()
        .and_then(|views| views.gent_reviews())
        .map(|(reviews, settings)| reviews.connection(&durable, settings));
    let mut binding = Binding::default();
    // Owned by this socket only. Dropping the future on disconnect or
    // shutdown also drops its reviews, including during an exchange.
    #[cfg(all(feature = "native-secrets", not(test)))]
    let review_pid = pid.filter(|_| review_pairs.is_some());
    #[cfg(any(test, not(feature = "native-secrets")))]
    let review_pid = pid;
    let review_peer = secret_review::Peer::capture(
        &stream,
        review_pid,
        tool_connection,
        #[cfg(test)]
        audit.as_ref().map(|a| a.pid()),
    );
    #[cfg(any(test, feature = "native-secrets"))]
    let mut evidence = secret_review::installed::Check::new(
        &review_peer,
        &admission,
        &lifecycle,
        resources.paths(),
        daemon,
        #[cfg(test)]
        audit.as_deref(),
        #[cfg(not(test))]
        review_pairs.as_deref(),
    );
    let mut secrets = crate::execution::SecretConnection::default();
    let mut review_root: Option<secret_review::Root> = None;
    let mut anonymous_count = AnonymousCount::default();
    // Persistent binds share a journal, so remember the exact session too.
    let mut inspection_session = None;
    let mut checkout_watch = checkout::Watch::default();
    let mut partial = None;
    let mut transfer = Transfer::default();
    let mut tool_summaries = RequestPace::default();
    let mut first_request = true;
    let mut stream = BufReader::new(stream);
    loop {
        let idle = idle_limit.map_or(transfer.idle_timeout(), |limit| {
            limit.min(transfer.idle_timeout())
        });
        let idle = if partial.is_some() {
            idle.min(Duration::from_secs(60))
        } else {
            idle
        };
        let staged = secrets.staged_deadline();
        let idle = staged.map_or(idle, |end| {
            idle.min(end.saturating_duration_since(Instant::now()))
        });
        let frame = tokio::time::timeout(idle, anonymous_count.read_frame(&mut stream))
            .await
            .map_err(|_| RuntimeError::State("idle local client timed out".into()))??;
        let Some(frame) = frame else {
            return Ok(());
        };
        #[cfg(test)]
        if let Some(audit) = &audit {
            audit.incoming(&frame);
        }
        let mut traced = crate::perf_trace::daemon::Request::begin(&frame);
        let mut request: ClientRequest = match serde_json::from_slice(&frame) {
            Ok(request) => request,
            Err(error) => {
                if let Some(gent) = &gent {
                    gent.disconnect();
                }
                #[cfg(any(test, feature = "native-secrets"))]
                evidence.reset();
                secrets.reset();
                review_root = None;
                let Some(response) = undecodable(&frame, &error) else {
                    return Err(error.into());
                };
                tokio::time::timeout(
                    Duration::from_secs(30),
                    framing::write_frame(stream.get_mut(), &response),
                )
                .await
                .map_err(|_| RuntimeError::State("slow local client timed out".into()))??;
                continue;
            }
        };
        if !matches!(request.action, ClientAction::StoreBlobPart { .. })
            || request.version != PROTOCOL_VERSION
        {
            partial = None;
        }
        if let Some(traced) = &mut traced {
            traced.decoded();
        }
        if let Some(gent) = &gent {
            if request.version != PROTOCOL_VERSION {
                gent.disconnect();
            } else {
                gent.observe(&request.action);
            }
        }
        // Session references always name persistent chats. Looking one up
        // must not change which chat subsequent requests use.
        let bound = binding.current();
        // The primary socket checks daemon identity after a durable
        // bind. Only a read-only Inspect uses the lifecycle version here.
        let inspect = request.version == LIFECYCLE_PROTOCOL_VERSION
            && matches!(
                &request.action,
                ClientAction::Lifecycle(LifecycleCommand::Inspect)
            );
        let reviewing = matches!(&request.action, ClientAction::SecretReview(_));
        #[cfg(any(test, feature = "native-secrets"))]
        let dedicated = evidence.dedicated();
        // Keep process inspection off ordinary unregistered traffic.
        #[cfg(any(test, feature = "native-secrets"))]
        let check_peer = reviewing || evidence.bound();
        #[cfg(not(any(test, feature = "native-secrets")))]
        let check_peer = false;
        let detaching = secret_review::ENABLED
            && matches!(&request.action, ClientAction::SecretReview(action)
            if matches!(action.as_ref(), secret_use::Exchange::Detach { .. }));
        if (request.version != PROTOCOL_VERSION && !inspect)
            || secret_review::rebinds(&request.action)
            || bound.is_some()
            || (check_peer
                && review_root.is_some()
                && review_peer.current(stream.get_ref()).is_none())
        {
            #[cfg(any(test, feature = "native-secrets"))]
            evidence.reset();
            secrets.reset();
            review_root = None;
        }
        // Spend a one-turn opt-in before admission. Even a refused start
        // cannot transfer it to a later turn on the same connection.
        // A stage must be followed immediately by its explicit submission.
        // A spent, lost or changed correlation never becomes a plain start.
        let review_start = if staged.is_some() {
            let Some(start) = secrets.native_start(daemon, review_root, &mut request.action) else {
                return Ok(());
            };
            Some(start)
        } else {
            // Only the test fixture can promote a plain StartTurn.
            #[cfg(test)]
            let start = (!inspect)
                .then(|| secrets.take_start(daemon, review_root, &request.action))
                .flatten();
            #[cfg(not(test))]
            let start = None;
            start
        };
        let starting_review = review_start.is_some();
        // Never reinterpret a lost or spent opt-in as a plain submission.
        #[cfg(any(test, feature = "native-secrets"))]
        if dedicated && !reviewing && !starting_review {
            // Only the test sharing fixture looks up assignments here.
            let assignment = cfg!(test)
                && request.version == PROTOCOL_VERSION
                && matches!(
                    &request.action,
                    ClientAction::GetAgent { .. } | ClientAction::GetActiveRun { .. }
                );
            if !(inspect || assignment) || evidence.attached(stream.get_ref()).is_none() {
                return Ok(());
            }
        }
        let journal = match request.action {
            ClientAction::ResolveSession { .. } => &durable,
            _ => bound.as_ref().map_or(&durable, |chat| &chat.journal),
        };
        let blobs = bound.as_ref().map_or(&durable_blobs, |chat| &chat.blobs);
        let previews = bound
            .as_ref()
            .map(|chat| &chat.previews)
            .or(durable_previews.as_ref());
        let mut written = None;
        // The notices of a preview this answer hands over, delivered once
        // it is written (CP §3.4).
        let mut delivery = None;
        let wants_checkout = matches!(
            request.action,
            ClientAction::GetSessionActivity { checkout: true, .. }
        );
        let creates_chat = crate::trust::creates_chat(&request.action, bound.is_some());
        // A preview opt-in and writes that can invalidate it must be
        // ordered with closing admission. See withdrawal below.
        let preview_update = matches!(request.action, ClientAction::PreviewUpdate { .. });
        let draft_change = bound.as_ref().is_some_and(|chat| !chat.is_anonymous())
            && (matches!(
                request.action,
                ClientAction::SetProjectTrust(_)
                    | ClientAction::ReloadSessionResources { .. }
                    | ClientAction::ListExtensionCommands { reload: true, .. }
            ) || matches!(&request.action, ClientAction::Mcp(request)
                if !matches!(request.action, McpSessionAction::View { .. })));
        let mut activity = if matches!(
            &request.action,
            ClientAction::PreviewUpdate { allow: true, .. }
                | ClientAction::OpenEphemeral { .. }
                | ClientAction::OpenAnonymous { .. }
                | ClientAction::ReconcileEphemeralEffect { .. }
                | ClientAction::Execute(_)
                | ClientAction::StartTurn(_)
                | ClientAction::StartFirstTurn(_)
                | ClientAction::StartFirstGoal(_)
                | ClientAction::StartFirstShell(_)
                | ClientAction::StartHeldTurn { .. }
                | ClientAction::ResumeTurn(_)
                | ClientAction::SteerTurn(_)
                | ClientAction::GoalCommand(_)
                | ClientAction::AgentCommand(_)
                | ClientAction::ClearAgentList { .. }
                | ClientAction::DecideMemoryMigration { .. }
                | ClientAction::GentSecretDecision { .. }
                | ClientAction::KillJob { .. }
                | ClientAction::StoreBlobPart { .. }
                | ClientAction::StoreImageBlob { .. }
                | ClientAction::StoreTextBlob { .. }
                | ClientAction::SetChatModels(_)
                | ClientAction::SetObserverSettings { .. }
                | ClientAction::RunExtensionCommand(_)
                | ClientAction::SessionEnvironment(_)
                | ClientAction::Environments(EnvironmentAction::Purge { dry_run: false, .. })
                | ClientAction::DeliverExternalMail(_)
        ) || draft_change
            || matches!(&request.action, ClientAction::BranchSummary(action)
            if matches!(action.as_ref(), BranchSummaryAction::Start(_)))
            || matches!(&request.action, ClientAction::UserShell(action) if matches!(action.as_ref(), UserShellAction::Start(_)))
            || matches!(&request.action, ClientAction::Compact(action)
                if matches!(action.as_ref(), CompactionAction::Start(_)))
            || matches!(&request.action, ClientAction::SessionTransfer(action)
            if matches!(
                action.as_ref(),
                SessionTransferAction::Commit { .. } | SessionTransferAction::CommitForeign(_)
            ))
            || matches!(&request.action, ClientAction::Models(command)
                if matches!(command.as_ref(), ModelCommand::Install(_) | ModelCommand::RetryInstall { .. } | ModelCommand::Remove { .. } | ModelCommand::ConfirmRemoval { .. }))
        {
            admission.enter().map(Some)
        } else {
            Ok(None)
        };
        let accepts_lifecycle = request.version == LIFECYCLE_PROTOCOL_VERSION
            && matches!(request.action, ClientAction::Lifecycle(_));
        let may_set_launch = std::mem::take(&mut first_request);
        let gent_poll = matches!(&request.action, ClientAction::GetMailboxSummary { session_id, gent_secrets: true }
            if inspection_session.is_none_or(|id| id == *session_id));
        let poll = match &request.action {
            ClientAction::GetMailboxSummary { session_id, .. } if bound.is_none() => {
                Some(*session_id)
            }
            _ => None,
        };
        let media_decision = match &request.action {
            ClientAction::AgentCommand(command) => match command.command {
                AgentUserCommand::DecideMedia { review, allow } => {
                    Some((command.session_id, review, allow))
                }
                _ => None,
            },
            _ => None,
        };
        let decision = match &request.action {
            ClientAction::AgentCommand(command) => match command.command {
                AgentUserCommand::DecideModel { review, allow } => {
                    Some((command.session_id, review, allow))
                }
                _ => None,
            },
            _ => None,
        };
        // A bound writer either finishes before a first send takes its
        // snapshot, or observes a retired draft. Keep long polls, reads
        // and interrupts independent of the project scan.
        let _writing_draft = if let Some(chat) = bound
            && !chat.is_anonymous()
            && !preview_update
            && matches!(activity, Ok(Some(_)))
        {
            chat.touch();
            Some(chat.promotion.clone().read_owned().await)
        } else {
            None
        };
        let capacity_for = match &request.action {
            ClientAction::ListAgents {
                parent_id,
                after: None,
                include_capacity: true,
                ..
            } if bound.is_none() => Some(*parent_id),
            _ => None,
        };
        let inventory_for = match &request.action {
            ClientAction::GetSessionResources { session_id }
            | ClientAction::ReloadSessionResources { session_id }
                if bound.is_none() =>
            {
                Some(*session_id)
            }
            _ => None,
        };
        let result = if request.version != PROTOCOL_VERSION && !accepts_lifecycle {
            Err(version_mismatch(request.version))
        } else if let Err(error) = &activity {
            Err(error.clone())
        } else if bound.as_ref().is_some_and(|chat| chat.promoted())
            && !matches!(
                request.action,
                ClientAction::BindSession { .. }
                    | ClientAction::BindEphemeral { .. }
                    | ClientAction::OpenEphemeral { .. }
            )
        {
            Err(protocol(
                ErrorCode::Conflict,
                "This draft has already been saved.",
            ))
        } else if let ClientAction::SecretReview(exchange) = request.action {
            // This exchange has no journal action or replay receipt. In
            // particular a retry on a fresh socket cannot inherit ownership.
            if secret_review::ENABLED
                && let (Some(root), Some(daemon), Some(views)) = (review_root, daemon, &mail_views)
                && bound.is_none()
                && inspection_session == Some(root.session)
                && root.accepts(&exchange)
                && let Ok(_permit) = admission.enter()
            {
                #[cfg(any(test, feature = "native-secrets"))]
                if !secret_review::installed::allowed(
                    stream.get_ref(),
                    evidence.prepare(stream.get_ref(), &exchange),
                )
                .await
                {
                    return Ok(());
                }
                tokio::select! {
                    biased;
                    () = hung_up(&mut stream) => return Ok(()),
                    reply = secrets.exchange(views, daemon, root, *exchange) => reply.map(|reply| ServerResult::SecretReview(Box::new(reply)))
                        .ok_or_else(secret_review::denied),
                }
            } else {
                Err(secret_review::denied())
            }
        } else if (matches!(&request.action, ClientAction::AgentCommand(command)
                if matches!(command.command, AgentUserCommand::Spawn(_) | AgentUserCommand::DecideModel { .. } | AgentUserCommand::DecideMedia { .. }))
            || matches!(
                &request.action,
                ClientAction::SetChatModels(_)
                    | ClientAction::SetObserverSettings { .. }
                    | ClientAction::DecideMemoryMigration { .. }
            ))
            && (tool_connection || quip_tools::is_tool_process(pid))
        {
            Err(protocol(
                ErrorCode::InvalidRequest,
                "Only a user terminal can change chat models or observer settings, start or approve a child, or decide memory migration",
            ))
        } else if let ClientAction::GentSecretDecision {
            session_id,
            review,
            decision,
        } = request.action
        {
            let reviewed = if bound.is_none()
                && !tool_connection
                && !quip_tools::is_tool_process(pid)
                && let Some(gent) = &gent
            {
                tokio::select! {
                    biased;
                    () = hung_up(&mut stream) => return Ok(()),
                    answer = tokio::time::timeout(Duration::from_secs(5), gent.decide(session_id, review, decision)) => {
                        match answer {
                            Ok(answer) if !quip_tools::is_tool_process(pid) => answer,
                            _ => {
                                gent.disconnect();
                                None
                            }
                        }
                    },
                }
            } else {
                None
            };
            reviewed.ok_or_else(|| {
                protocol(
                    ErrorCode::Conflict,
                    "This terminal has no current Gent request for that chat.",
                )
            })
        } else if let Some((session, id, allow)) = media_decision {
            if bound.is_none()
                && media_offer == Some((session, id))
                && mail_views
                    .as_ref()
                    .is_some_and(|views| views.decide_media(session, id, allow))
            {
                media_offer = None;
                Ok(ServerResult::MediaDecisionRecorded)
            } else {
                Err(protocol(
                    ErrorCode::Conflict,
                    "This terminal has no matching media install request.",
                ))
            }
        } else if let Some((session, id, allow)) = decision {
            if bound.is_none()
                && offered == Some((session, id))
                && mail_views
                    .as_ref()
                    .is_some_and(|views| views.decide(session, id, allow))
            {
                offered = None;
                Ok(ServerResult::ChildModelDecisionRecorded)
            } else {
                Err(protocol(
                    ErrorCode::Conflict,
                    "This terminal has no matching agent request. Check the current chat.",
                ))
            }
        } else if matches!(request.action, ClientAction::GetToolSummaries { .. })
            && !tool_summaries.admit(Instant::now(), TOOL_SUMMARY_REQUESTS_PER_SECOND)
        {
            Err(protocol(
                ErrorCode::Busy,
                "tool summaries are limited to 4 requests a second on one connection",
            ))
        } else if let ClientAction::SetLaunchResources(launch) = request.action {
            if may_set_launch {
                resources.set_launch(launch)
            } else {
                Err(protocol(
                    ErrorCode::InvalidRequest,
                    "launch resources must be set on a new connection",
                ))
            }
        } else if let ClientAction::SessionTransfer(action) = request.action {
            // Transfers always address the persistent journal, even from a
            // connection bound to an ephemeral chat.
            let activity = activity.as_mut().ok().and_then(Option::take);
            transfer.handle(&transfer_services, *action, activity).await
        } else if let ClientAction::Models(command) = request.action {
            match *command {
                ModelCommand::Remove { model, keep_files } => {
                    engine_request(
                        &engine,
                        EngineRequest::Remove {
                            model,
                            action: Removal::Direct { keep_files },
                        },
                    )
                    .await?
                }
                ModelCommand::PreviewRemoval { model } => {
                    engine_request(
                        &engine,
                        EngineRequest::Remove {
                            model,
                            action: Removal::Preview,
                        },
                    )
                    .await?
                }
                ModelCommand::ConfirmRemoval { model, revision } => {
                    engine_request(
                        &engine,
                        EngineRequest::Remove {
                            model,
                            action: Removal::Confirm(revision),
                        },
                    )
                    .await?
                }
                command => models.handle(command).await,
            }
        } else if let ClientAction::Environments(action) = request.action {
            // Snapshot files belong to the persistent store, even on a
            // connection bound to an ephemeral chat.
            let activity = activity.as_mut().ok().and_then(Option::take);
            environment_purge::serve(&durable, &state, action, activity).await
        } else if matches!(
            request.action,
            ClientAction::OpenEphemeral { .. } | ClientAction::OpenAnonymous { .. }
        ) {
            let opened = match request.action {
                ClientAction::OpenEphemeral {
                    request,
                    environment,
                } => ephemeral_chats.open(*request, environment, &durable).await,
                ClientAction::OpenAnonymous {
                    request,
                    environment,
                    source,
                } => {
                    ephemeral_chats
                        .open_anonymous(
                            *request,
                            environment,
                            source,
                            bound.as_ref(),
                            &transfer_services,
                        )
                        .await
                }
                _ => unreachable!(),
            };
            match opened {
                Ok((chat, receipt)) => {
                    resources.trust().begin_opened(
                        &chat,
                        &receipt,
                        &durable,
                        resources.paths().launch.extensions.clone(),
                    );
                    inspection_session = Some(chat.id);
                    anonymous_count = AnonymousCount::default();
                    binding.bind(Some(chat));
                    Ok(receipt)
                }
                Err(error) => Err(error),
            }
        } else if let ClientAction::BindSession { session_id }
        | ClientAction::BindEphemeral { session_id, .. } = request.action
        {
            // An attached observer can consume the final event after the chat has
            // disappeared from the picker. Only the opener can join an idle chat.
            let chat = match request.action {
                ClientAction::BindEphemeral { creation, .. } => {
                    ephemeral_chats.owned(session_id, creation).await
                }
                _ if bound
                    .as_ref()
                    .is_some_and(|chat| !chat.promoted() && chat.id == session_id) =>
                {
                    bound.clone()
                }
                _ => ephemeral_chats.active(session_id).await,
            };
            let journal = match &chat {
                Some(chat) => Some(&chat.journal),
                None if matches!(request.action, ClientAction::BindEphemeral { .. }) => None,
                None => Some(&durable),
            };
            let session = match journal {
                Some(journal) => journal
                    .call(move |store| store.get_session(session_id))
                    .await
                    .map_err(store_error),
                None => Err(protocol(ErrorCode::NotFound, "Ephemeral chat unavailable.")),
            };
            match session {
                Ok(session) if session.archived => Err(protocol(
                    ErrorCode::NotFound,
                    if chat.is_some() {
                        "This chat was deleted.".to_owned()
                    } else {
                        format!(
                            "This chat was deleted. Restore it with quip session unarchive {}.",
                            session.id
                        )
                    },
                )),
                Ok(session) => {
                    let ephemeral = chat.is_some();
                    if !ephemeral
                        && session.id == session_id
                        && let Some(peer) = review_peer.current(stream.get_ref())
                        && let Some(root) = secret_review::Root::new(&session)
                    {
                        secrets.set_peer(peer.clone());
                        review_root = Some(root);
                    }
                    inspection_session = Some(session_id);
                    anonymous_count = AnonymousCount::default();
                    binding.bind(chat);
                    Ok(ServerResult::BoundSession { session, ephemeral })
                }
                Err(error) => Err(error),
            }
        } else if let ClientAction::PreviewUpdate {
            session_id,
            creation,
            allow,
        } = request.action
        {
            match bound {
                Some(chat) if !allow => {
                    // An accepted withdrawal must hold admission until the
                    // lease is cleared. After admission closes, clear it for
                    // any future attempt, but do not promise to stop the
                    // current switch. The client still carries its draft.
                    let permit = admission.enter();
                    let result = chat.preview_update(session_id, creation, false).await;
                    permit.and(result)
                }
                Some(chat) => chat.preview_update(session_id, creation, true).await,
                None => Err(protocol(ErrorCode::Conflict, "Bind the preview first.")),
            }
        } else if matches!(request.action, ClientAction::ListEphemeral) {
            ephemeral_chats.list().await
        } else if let ClientAction::DeliverExternalMail(delivery) = &request.action
            && (bound.is_some() || ephemeral_chats.contains(delivery.session_id).await)
        {
            // gent-host: an ephemeral chat's mail would not outlive it.
            Ok(ServerResult::ExternalMail(Box::new(
                ExternalMailOutcome::Refused {
                    refusal: ExternalMailRefusal::NotDeliverable,
                    message: "Ephemeral chats cannot receive external mail.".into(),
                },
            )))
        } else if let ClientAction::GetSessionCard { session_id } = request.action
            && let Some(chat) = ephemeral_chats.active(session_id).await
        {
            chat.journal
                .call(move |store| store.session_card(session_id))
                .await
                .map(ServerResult::SessionCard)
                .map_err(store_error)
        } else if bound.is_none()
            && let Some(id) = mutation_session(&request.action)
            && ephemeral_chats.contains(id).await
        {
            Err(protocol(
                ErrorCode::InvalidRequest,
                "bind the ephemeral session before sending commands",
            ))
        } else if bound.is_some() && unsupported_ephemeral(&request.action) {
            Err(protocol(
                ErrorCode::InvalidRequest,
                "this operation requires a persistent chat",
            ))
        } else if bound.is_none()
            && let Some(views) = &mail_views
            && let Err(error) = secret_input::scrub(views, &mut request.action).await
        {
            Err(error)
        } else if let Err(error) =
            environment::check_command(journal, &state, &request.action).await
        {
            Err(error)
        } else if let ClientAction::InspectPrompt { session_id } = request.action {
            if inspection_session != Some(session_id) {
                Err(protocol(
                    ErrorCode::InvalidRequest,
                    "bind this chat before inspecting its prompt",
                ))
            } else {
                tokio::select! {
                    result = inspector.inspect(journal, session_id, blobs) => result.map(ServerResult::PromptInspection),
                    () = hung_up(&mut stream) => return Ok(()),
                }
            }
        } else if let ClientAction::GetSessionResources { session_id } = request.action {
            resources
                .query(journal, bound.as_ref(), session_id, None)
                .await
        } else if let ClientAction::ExpandPromptTemplate {
            session_id,
            input,
            templates_only,
        } = request.action
        {
            if templates_only {
                resources
                    .expand_template(journal, bound.as_ref(), session_id, input)
                    .await
            } else {
                resources
                    .query(journal, bound.as_ref(), session_id, Some(input))
                    .await
            }
        } else if let ClientAction::ReloadSessionResources { session_id } = request.action {
            crate::execution::reload::reload(
                control.as_ref(),
                &admission,
                &resources,
                journal,
                bound.as_ref(),
                session_id,
            )
            .await?
        } else if let ClientAction::GetProjectTrust { session_id } = request.action {
            resources
                .trust()
                .view(
                    journal,
                    bound.as_ref(),
                    session_id,
                    resources.paths().launch.extensions.clone(),
                )
                .await
        } else if let ClientAction::SetProjectTrust(update) = request.action {
            resources
                .trust()
                .choose(
                    &durable,
                    journal,
                    bound.as_ref(),
                    resources.paths().launch.extensions.clone(),
                    *update,
                )
                .await
        } else if matches!(request.action, ClientAction::GetDisplayProfile) {
            Ok(ServerResult::DisplayProfile(
                crate::execution::DaemonDisplay::answer(display_profile.as_ref()).await,
            ))
        } else if let ClientAction::MonitorEngine = &request.action {
            engine_request(&engine, EngineRequest::Monitor).await?
        } else if let ClientAction::Engine(_) | ClientAction::Capacity(_) = &request.action {
            let request = match request.action {
                ClientAction::Engine(command) => EngineRequest::Engine(command),
                ClientAction::Capacity(command) => EngineRequest::Capacity(*command),
                _ => unreachable!("engine request"),
            };
            engine_request(&engine, request).await?
        } else if let ClientAction::Lifecycle(command) = &request.action {
            let (reply, response) = oneshot::channel();
            let (after_write, write_complete) = oneshot::channel();
            match lifecycle.try_send(LifecycleControl {
                command: command.clone(),
                reply,
                written: write_complete,
            }) {
                Ok(()) => {
                    written = Some(after_write);
                    response.await.map_err(|_| RuntimeError::WorkerStopped)?
                }
                Err(_) => Err(protocol(
                    ErrorCode::Busy,
                    "lifecycle queue is full or closing",
                )),
            }
        } else if let ClientAction::SteerTurn(steering) = &request.action {
            Ok(ServerResult::SteeringRequested(
                previews.is_some_and(|previews| previews.steer(steering)),
            ))
        } else if let ClientAction::GetTurnPreview { run_id, after } = &request.action {
            let fetched = previews.and_then(|previews| previews.fetch(*run_id, after.as_ref()));
            Ok(ServerResult::TurnPreview(fetched.map(|fetched| {
                delivery = fetched.delivery;
                fetched.preview
            })))
        } else if let ClientAction::InspectTurnPreview { lease, stream_id } = &request.action {
            let preview = inspection_session
                .and_then(|session_id| previews?.inspect(session_id, *lease, stream_id));
            Ok(ServerResult::TurnPreview(preview))
        } else if let ClientAction::GetTurnPhase { run_id } = &request.action {
            Ok(ServerResult::TurnPhase(
                previews.and_then(|previews| previews.phase(*run_id)),
            ))
        } else if let ClientAction::WaitEvents {
            session_id,
            after,
            limit,
            preview,
            wait_ms,
        } = request.action
        {
            // The long-poll waits here, off the journal worker, and a client
            // that hangs up ends it.
            let request = WaitEvents {
                session_id,
                after,
                limit,
                preview,
                wait_ms,
            };
            tokio::select! {
                result = wait_events(journal, previews, request) => {
                    result.map(|(wait, handed)| {
                        delivery = handed;
                        ServerResult::EventWait(Box::new(wait))
                    })
                }
                () = hung_up(&mut stream) => return Ok(()),
            }
        } else if let ClientAction::ReadContext {
            session_id,
            offset,
            limit,
        } = request.action
        {
            // A projection reads the journal in several jobs, so it runs here,
            // between other clients' jobs, and a client that hangs up ends it.
            tokio::select! {
                result = read_context(journal, session_id, offset, limit) => {
                    result.map(|page| ServerResult::Context(Box::new(page)))
                }
                () = hung_up(&mut stream) => return Ok(()),
            }
        } else if let ClientAction::PollAnonymousStats { session_id } = request.action {
            if bound
                .as_ref()
                .is_some_and(|chat| chat.id == session_id && chat.is_anonymous())
            {
                anonymous_count.poll(journal, session_id, blobs).await
            } else {
                Err(protocol(
                    ErrorCode::InvalidRequest,
                    "requires the anonymous owner",
                ))
            }
        } else if let ClientAction::GetSessionStats {
            session_id,
            aggregate_only,
        } = request.action
        {
            tokio::select! {
                result = session_stats(journal, session_id, aggregate_only, blobs, &stats_admission, &blob_admission) => result,
                () = hung_up(&mut stream) => return Ok(()),
            }
        } else if let ClientAction::ListSessionCards { ids } = request.action {
            // performance: one journal job per card, so other clients' jobs
            // run between them, and a client that hangs up ends the reads.
            let view = mail_views
                .as_ref()
                .map_or(quip_store::MailView::STOPPED, |views| views.view());
            let ephemeral = bound.is_some();
            tokio::select! {
                result = crate::session_cards::cards(journal, blobs, view, ephemeral, ids) => result,
                () = hung_up(&mut stream) => return Ok(()),
            }
        } else if let ClientAction::ReadBlob {
            reference,
            offset,
            length,
        } = &request.action
        {
            if *length > MAX_BLOB_CHUNK_BYTES || *length == 0 {
                Err(protocol(
                    ErrorCode::InvalidRequest,
                    "blob reads require a length between 1 and 65536 bytes",
                ))
            } else {
                let reference = reference.clone();
                let (offset, length) = (*offset, *length as usize);
                let blobs = blobs.clone();
                let owner = journal.clone();
                let permit = blob_admission
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| RuntimeError::WorkerStopped)?;
                tokio::task::spawn_blocking(move || {
                    let (_permit, _owner) = (permit, owner);
                    let bytes = blobs
                        .read_range(&reference, offset, length)
                        .map_err(store_error)?;
                    Ok(ServerResult::BlobChunk {
                        reference,
                        offset,
                        bytes,
                    })
                })
                .await
                .map_err(|_| RuntimeError::WorkerStopped)?
            }
        } else if let ClientAction::ClearAgentList { parent_id } = request.action {
            if bound.is_none()
                && inspection_session == Some(parent_id)
                && !tool_connection
                && !quip_tools::is_tool_process(pid)
                && let Ok(Some(permit)) = activity
            {
                agent_list::clear(journal, state.clone(), parent_id, permit).await
            } else {
                Err(protocol(
                    ErrorCode::InvalidRequest,
                    "Open this saved chat in a Quip terminal before clearing its agent list.",
                ))
            }
        } else if let ClientAction::ListAgents {
            parent_id,
            after,
            limit,
            visible_only: true,
            ..
        } = request.action
            && bound.is_none()
        {
            agent_list::list(journal, state.clone(), parent_id, after, limit).await
        } else if let ClientAction::GetToolPatch { tool_id, max_bytes } = &request.action {
            if *max_bytes == 0 || *max_bytes > MAX_TOOL_PATCH_BYTES {
                Err(protocol(
                    ErrorCode::InvalidRequest,
                    "tool patches require max_bytes between 1 and 1048576",
                ))
            } else {
                let (tool_id, max_bytes) = (*tool_id, *max_bytes as usize);
                match journal.call(move |store| store.tool_patch(tool_id)).await {
                    Err(error) => Err(store_error(error)),
                    Ok(record) => {
                        let blobs = blobs.clone();
                        let owner = journal.clone();
                        // Only a moved patch reads a blob, off the connection task.
                        let permit = match record.source {
                            quip_store::PatchSource::Moved(_) => Some(
                                blob_admission
                                    .clone()
                                    .acquire_owned()
                                    .await
                                    .map_err(|_| RuntimeError::WorkerStopped)?,
                            ),
                            _ => None,
                        };
                        tokio::task::spawn_blocking(move || {
                            let (_permit, _owner) = (permit, owner);
                            let text = record.read(&blobs, max_bytes).map_err(patch_error)?;
                            Ok(ServerResult::ToolPatch {
                                patch: text.patch,
                                truncated: text.truncated,
                                blob: text.blob,
                                display: text.display,
                            })
                        })
                        .await
                        .map_err(|_| RuntimeError::WorkerStopped)?
                    }
                }
            }
        } else if matches!(
            &request.action,
            ClientAction::StoreBlobPart { .. }
                | ClientAction::StoreTextBlob { .. }
                | ClientAction::StoreImageBlob { .. }
        ) {
            let image = matches!(
                request.action,
                ClientAction::StoreImageBlob { .. }
                    | ClientAction::StoreBlobPart { image: true, .. }
            );
            let limit = if image {
                MAX_UPLOAD_IMAGE_BYTES
            } else {
                MAX_STORED_TEXT_BYTES
            };
            let uploaded = match &request.action {
                ClientAction::StoreBlobPart { .. } => {
                    uploads::accept(&mut partial, &request.action).map(Some)
                }
                ClientAction::StoreImageBlob { base64 }
                | ClientAction::StoreTextBlob { base64 }
                    if base64.len() > limit.div_ceil(3) * 4 =>
                {
                    Err(protocol(
                        ErrorCode::InvalidRequest,
                        "blob upload exceeds the size limit",
                    ))
                }
                _ => Ok(None),
            };
            match uploaded {
                Err(e) => Err(e),
                Ok(Some(uploads::Received::More(received))) => {
                    Ok(ServerResult::BlobProgress { received })
                }
                Ok(complete) => {
                    let text_filter = if !image
                        && bound.is_none()
                        && let Some(views) = &mail_views
                    {
                        views.input_filter(inspection_session).await
                    } else {
                        Ok(Default::default())
                    };
                    let encoded = match &request.action {
                        ClientAction::StoreImageBlob { base64 }
                        | ClientAction::StoreTextBlob { base64 } => Some(base64.clone()),
                        _ => None,
                    };
                    let blobs = blobs.clone();
                    let owner = journal.clone();
                    let activity = activity.as_mut().expect("admitted upload").take();
                    let permit = blob_admission
                        .clone()
                        .acquire_owned()
                        .await
                        .map_err(|_| RuntimeError::WorkerStopped)?;
                    tokio::task::spawn_blocking(move || {
                        let (_permit, _owner, _activity) = (permit, owner, activity);
                        let bytes = if let Some(uploads::Received::Complete(bytes)) = complete {
                            bytes
                        } else {
                            base64::engine::general_purpose::STANDARD
                                .decode(encoded.expect("single upload"))
                                .map_err(|_| {
                                    protocol(
                                        ErrorCode::InvalidRequest,
                                        "blob upload must use standard base64",
                                    )
                                })?
                        };
                        if bytes.len() > limit {
                            return Err(protocol(
                                ErrorCode::InvalidRequest,
                                if image {
                                    "blob upload exceeds 16 MiB"
                                } else {
                                    "blob upload exceeds 4 MiB"
                                },
                            ));
                        }
                        let (bytes, media_type) = if image {
                            let media_type = image_media_type(&bytes).ok_or_else(|| {
                                protocol(
                                    ErrorCode::InvalidRequest,
                                    "expected a PNG, JPEG, GIF or WebP image",
                                )
                            })?;
                            (bytes, media_type)
                        } else {
                            (
                                secret_input::checked_text(&text_filter?, bytes)?,
                                "text/plain",
                            )
                        };
                        let reference = blobs
                            .put(bytes.as_slice(), media_type, limit as u64)
                            .map_err(|error| {
                                if error.is_storage_full() {
                                    ProtocolError::storage_full(quip_types::StorageArea::Blobs)
                                } else {
                                    store_error(error)
                                }
                            })?;
                        Ok(ServerResult::StoredBlob(reference))
                    })
                    .await
                    .map_err(|_| RuntimeError::WorkerStopped)?
                }
            }
        } else if let ClientAction::StartTurn(command)
        | ClientAction::StartHeldTurn {
            request: command, ..
        }
        | ClientAction::ResumeTurn(command) = &request.action
            && let Err(error) = resources
                .check_launch(journal, bound.as_ref(), command)
                .await
        {
            Err(error)
        } else {
            let (reply, response) = oneshot::channel();
            // Extension commands can run for minutes. A client that hangs up
            // cancels its command instead of leaving it running unseen.
            let cancel_on_hangup = matches!(
                &request.action,
                ClientAction::ListExtensionCommands { .. } | ClientAction::RunExtensionCommand(_)
            );
            if matches!(
                &request.action,
                ClientAction::StartTurn(_)
                    | ClientAction::StartFirstTurn(_)
                    | ClientAction::StartFirstGoal(_)
                    | ClientAction::StartFirstShell(_)
                    | ClientAction::CancelFirstShell(_)
                    | ClientAction::StartHeldTurn { .. }
                    | ClientAction::ResumeTurn(_)
                    | ClientAction::CancelTurn(_)
                    | ClientAction::CancelScheduledRetry { .. }
                    | ClientAction::GoalCommand(_)
                    | ClientAction::GetMcpStatus
                    | ClientAction::GetExtensionStatus
                    | ClientAction::ListExtensionCommands { .. }
                    | ClientAction::RunExtensionCommand(_)
                    | ClientAction::GetChatModels { .. }
                    | ClientAction::SetChatModels(_)
                    | ClientAction::ListChatModels
                    | ClientAction::CheckProvider { .. }
                    | ClientAction::AgentCommand(_)
                    | ClientAction::DecideMemoryMigration { .. }
                    | ClientAction::KillJob { .. }
                    | ClientAction::Mcp(_)
                    | ClientAction::DeliverExternalMail(_)
            ) || (control.is_some()
                && (matches!(
                    &request.action,
                    ClientAction::BranchSummary(_)
                        | ClientAction::Compact(_)
                        | ClientAction::UserShell(_)
                        | ClientAction::SessionEnvironment(_)
                ) || matches!(&request.action, ClientAction::Execute(request)
                    if matches!(request.command, Command::ArchiveSession { .. }))))
            {
                // A first submission uses a separate, unbound connection.
                // Close the preview before dispatch, even on a refusal.
                let draft = match &request.action {
                    ClientAction::StartFirstTurn(request) => {
                        ephemeral_chats.owned(request.draft, request.creation).await
                    }
                    ClientAction::StartFirstGoal(request) => {
                        ephemeral_chats.owned(request.draft, request.creation).await
                    }
                    ClientAction::StartFirstShell(request)
                    | ClientAction::CancelFirstShell(request) => {
                        ephemeral_chats.owned(request.draft, request.creation).await
                    }
                    _ => None,
                };
                if let Some(chat) = &draft {
                    chat.touch();
                }
                if let Some(control) = &control {
                    // Client timeouts can leave the first connection in
                    // preparation. A second connection must see its commit
                    // or refusal before doing its own checks. This lock is
                    // never awaited by the supervisor.
                    let _promotion = match &draft {
                        // Cancellation fences a first shell without waiting
                        // for the project scan that it can interrupt.
                        Some(_) if matches!(request.action, ClientAction::CancelFirstShell(_)) => {
                            None
                        }
                        Some(chat) => Some(chat.promotion.write().await),
                        None => None,
                    };
                    let first = match &request.action {
                        ClientAction::StartFirstTurn(request) => Some(
                            Box::pin(crate::execution::first_turn::prepare(
                                &resources,
                                draft.as_ref(),
                                journal,
                                request,
                            ))
                            .await,
                        ),
                        ClientAction::StartFirstGoal(request) => Some(
                            Box::pin(crate::execution::first_turn::prepare(
                                &resources,
                                draft.as_ref(),
                                journal,
                                request,
                            ))
                            .await,
                        ),
                        ClientAction::StartFirstShell(request) => Some(
                            Box::pin(crate::execution::first_turn::prepare(
                                &resources,
                                draft.as_ref(),
                                journal,
                                request,
                            ))
                            .await,
                        ),
                        _ => None,
                    };
                    let mcp_review = if let ClientAction::Mcp(mcp) = &request.action {
                        Box::pin(resources.trust().review_mcp(
                            journal,
                            bound.as_ref(),
                            mcp.session_id,
                            resources.paths().launch.extensions.clone(),
                        ))
                        .await
                    } else {
                        None
                    };
                    let gent_submission = match (&gent, &request.action) {
                        (Some(gent), ClientAction::StartTurn(command))
                            if !starting_review
                                && bound.is_none()
                                && !tool_connection
                                && !quip_tools::is_tool_process(pid) =>
                        {
                            gent.submit(command)
                        }
                        _ => None,
                    };
                    #[cfg(any(test, feature = "native-secrets"))]
                    if starting_review
                        && !secret_review::installed::allowed(
                            stream.get_ref(),
                            evidence.transfer(stream.get_ref()),
                        )
                        .await
                    {
                        return Ok(());
                    }
                    match control.try_send(Control {
                        gent_submission,
                        review_start,
                        action: request.action,
                        first,
                        mcp_review,
                        launch: resources.paths().launch.clone(),
                        ephemeral: bound.clone(),
                        reply,
                        _activity: activity.as_mut().expect("admitted control").take(),
                        caller: crate::perf_trace::daemon::Caller::current(),
                    }) {
                        Ok(()) if cancel_on_hangup || starting_review => tokio::select! {
                            response = response => response.map_err(|_| RuntimeError::WorkerStopped)?,
                            () = hung_up(&mut stream) => return Ok(()),
                        },
                        Ok(()) => response.await.map_err(|_| RuntimeError::WorkerStopped)?,
                        Err(mpsc::error::TrySendError::Full(_)) => Err(protocol(
                            ErrorCode::Busy,
                            "execution queue is full; retry the same command ID",
                        )),
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            Err(protocol(ErrorCode::Busy, "daemon is shutting down"))
                        }
                    }
                } else if let ClientAction::StartFirstTurn(first) = request.action {
                    crate::execution::first_turn::journal_only(journal, first).await
                } else if let ClientAction::StartFirstGoal(first) = request.action {
                    crate::execution::first_turn::journal_only(journal, first).await
                } else if let ClientAction::CancelFirstShell(first) = request.action {
                    crate::execution::first_turn::shell_receipt(journal, first).await
                } else if let ClientAction::StartFirstShell(first) = request.action {
                    crate::execution::first_turn::journal_only(journal, first).await
                } else if matches!(request.action, ClientAction::ListExtensionCommands { .. }) {
                    // Extensions belong to the executor, so this daemon has none.
                    Ok(ServerResult::ExtensionCommands(
                        ExtensionCommandList::default(),
                    ))
                } else if matches!(request.action, ClientAction::ListChatModels) {
                    // A journal-only daemon routes no models.
                    Ok(ServerResult::ChatModelCatalog(ChatModelCatalog::default()))
                } else if let ClientAction::Mcp(mcp) = &request.action {
                    crate::mcp::view::journal_only(
                        journal,
                        bound.is_some(),
                        resources.paths(),
                        mcp.session_id,
                    )
                    .await
                } else if let ClientAction::DeliverExternalMail(delivery) = &request.action {
                    crate::execution::deliver_external_without_engine(journal, delivery).await
                } else {
                    Err(protocol(
                        ErrorCode::InvalidRequest,
                        "daemon has no configured inference endpoint",
                    ))
                }
            } else if (control.is_none() || !resources.paths().launch.uses_chat_defaults())
                && matches!(&request.action, ClientAction::Execute(request)
                    if matches!(request.command, Command::QueueWorkspaceInput { .. }))
            {
                Err(protocol(
                    ErrorCode::InvalidRequest,
                    "This connection cannot schedule prompts with saved chat settings.",
                ))
            } else if control.is_some() && actor_command(&request.action) {
                Err(protocol(
                    ErrorCode::InvalidRequest,
                    "actor commands belong to the executor; use start_turn, resume_turn, or cancel_turn",
                ))
            } else {
                let activity = activity.as_mut().expect("admitted journal job").take();
                let blobs = blobs.clone();
                let view = if reads_mail_state(&request.action) {
                    mail_views
                        .as_ref()
                        .map_or(quip_store::MailView::STOPPED, |views| views.view())
                } else {
                    quip_store::MailView::STOPPED
                };
                let job = crate::perf_trace::daemon::Job::begin();
                // Due reminders have no future deadline to recheck them
                // when a branch becomes active, a wait is cancelled or
                // the last queued input returns to the editor.
                // Signal after commit, even if the terminal disconnects.
                let (destination, wake) = match &request.action {
                    ClientAction::CancelTimer { .. }
                    | ClientAction::CancelWakeTimer { .. }
                    | ClientAction::CancelActiveAgents { .. } => {
                        (None, mail_views.as_ref().map(|views| views.signal_handle()))
                    }
                    ClientAction::Execute(request) => match &request.command {
                        Command::CreateSession { id, .. } | Command::ForkSession { id, .. } => {
                            (Some(*id), None)
                        }
                        Command::SelectBranch { .. }
                        | Command::NavigateTree { .. }
                        | Command::TakeQueuedInput { .. }
                        | Command::QueueWorkspaceInput { .. }
                        | Command::TakeQueuedInputs { .. } => {
                            (None, mail_views.as_ref().map(|views| views.signal_handle()))
                        }
                        // Between attempts a goal has no executor to notice steering.
                        Command::QueueGoalInput { input, .. }
                            if input.kind == QueuedInputKind::Steering =>
                        {
                            (None, mail_views.as_ref().map(|views| views.signal_handle()))
                        }
                        _ => (None, None),
                    },
                    _ => (None, None),
                };
                let saved_input = control.is_some()
                    && bound.is_none()
                    && resources.paths().launch.uses_chat_defaults();
                let submitted = ephemeral_chats
                    .enqueue(destination, || {
                        journal.0.try_send(Box::new(move |store| {
                            let _activity = activity;
                            let result = crate::perf_trace::daemon::Job::run(job, || {
                                dispatch(store, &blobs, view, saved_input, request.action)
                                    .map_err(store_error)
                            });
                            if result.is_ok()
                                && let Some(signal) = wake
                            {
                                signal.notify_one();
                            }
                            let _ = reply.send(result);
                        }))
                    })
                    .await;
                match submitted {
                    Err(error) => Err(error),
                    Ok(Ok(())) => response.await.map_err(|_| RuntimeError::WorkerStopped)?,
                    Ok(Err(mpsc::error::TrySendError::Full(_))) => Err(protocol(
                        ErrorCode::Busy,
                        "journal queue is full; retry the same command ID",
                    )),
                    Ok(Err(mpsc::error::TrySendError::Closed(_))) => {
                        return Err(RuntimeError::WorkerStopped);
                    }
                }
            }
        };
        if creates_chat {
            resources.trust().begin_created(
                &result,
                &durable,
                resources.paths().launch.extensions.clone(),
            );
        }
        let mut result = result;
        if wants_checkout
            && let Ok(ServerResult::SessionActivity {
                session, checkout, ..
            }) = &mut result
            && inspection_session == Some(session.id)
            && !session.archived
        {
            *checkout = checkout_watch
                .poll(session.id, session.effective_cwd())
                .await;
        }
        if let (Some(parent), Some(requests), Ok(ServerResult::Agents(agents))) =
            (capacity_for, &estimates, &mut result)
            && let Some(additional_agents) = agent_room(requests, parent).await
        {
            result = Ok(ServerResult::AgentsWithCapacity {
                agents: std::mem::take(agents),
                additional_agents,
            });
        }
        if let (Some(id), Some(views), Ok(response)) =
            (inventory_for, mail_views.as_ref(), &mut result)
        {
            let inventory = match response {
                ServerResult::SessionResources(inventory) => Some(inventory),
                ServerResult::ResourcesReloaded(reload) => Some(&mut reload.inventory),
                _ => None,
            };
            if let Some(inventory) = inventory {
                inventory.memory_migration = views.memory_offer(id).await;
            }
        }
        if let Ok(ServerResult::Activity(rows)) = &mut result {
            if rows
                .iter()
                .any(|row| row.model.is_empty() || row.effort.is_none())
                && let Some((model, thinking)) = display_profile
                    .as_ref()
                    .and_then(|display| display.activity())
            {
                for row in rows.iter_mut() {
                    if row.model.is_empty() {
                        row.model = model
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(128)
                            .collect();
                    }
                    if row.effort.is_none() && row.model == model {
                        row.effort = Some(thinking.into());
                    }
                }
            }
            for row in rows {
                // A committed tool start, retry or stop request outranks
                // an older generation preview.
                if matches!(row.state.as_str(), "Thinking" | "Waiting")
                    && let Some(phase) = row
                        .run_id
                        .and_then(|id| durable_previews.as_ref()?.activity(id))
                {
                    row.state = phase.into();
                }
            }
        }
        if let (Some(session), Ok(ServerResult::MailboxSummary(summary)), Some(views)) =
            (poll, &mut result, &mail_views)
            && !tool_connection
            && !quip_tools::is_tool_process(pid)
        {
            if let Some(previews) = &durable_previews {
                for child in &mut summary.active_agents {
                    previews.update_agent(child);
                }
                summary.combined_milli_tokens_per_second =
                    previews.combined_rate(session, &summary.active_agents);
            }
            if gent_poll && let Some(gent) = &gent {
                summary.gent_secret = gent.poll(session).await;
            }
            views.job_output(session, &mut summary.jobs).await;
            summary.child_model_review = views.poll_review(session);
            (summary.media_review, summary.media_progress) = views.poll_media(session);
            media_offer = summary.media_review.map(|r| (session, r.id));
            offered = summary.child_model_review.as_ref().map(|r| (session, r.id));
        }
        let result = match (result, &settings_hold) {
            (Ok(ServerResult::Goal(Some(mut view))), Some(hold)) => {
                goals::add_settings_reason(&mut view, hold);
                Ok(ServerResult::Goal(Some(view)))
            }
            (result, _) => result,
        };
        #[cfg(any(test, feature = "native-secrets"))]
        {
            if inspect && evidence.bound() && !evidence.accepts_status(stream.get_ref(), &result) {
                return Ok(());
            }
            if let Ok(ServerResult::SecretReview(reply)) = &result
                && !secret_review::installed::allowed(
                    stream.get_ref(),
                    evidence.reply(stream.get_ref(), reply),
                )
                .await
            {
                return Ok(());
            }
            if starting_review
                && !secret_review::installed::allowed(
                    stream.get_ref(),
                    evidence.confirm(stream.get_ref()),
                )
                .await
            {
                return Ok(());
            }
        }
        // A rejected protected start consumes the entire staging area.
        // Do not leave a private value behind for a later request.
        if detaching || ((starting_review || reviewing) && result.is_err()) {
            #[cfg(any(test, feature = "native-secrets"))]
            evidence.reset();
            secrets.reset();
            review_root = None;
        }
        if matches!(&result, Ok(ServerResult::SecretReview(_)))
            && (!admission.is_open() || review_peer.current(stream.get_ref()).is_none())
        {
            return Ok(());
        }
        let response = ServerResponse {
            version: if request.version == LIFECYCLE_PROTOCOL_VERSION {
                LIFECYCLE_PROTOCOL_VERSION
            } else {
                PROTOCOL_VERSION
            },
            request_id: request.request_id,
            result,
        };
        if let Some(traced) = &mut traced {
            traced.handled();
        }
        let encoded = framing::encode_frame(&response)?;
        #[cfg(test)]
        if let Some(audit) = &audit {
            audit.outgoing(&encoded);
        }
        if let Some(traced) = traced.take() {
            traced.finish(encoded.len().saturating_sub(1));
        }
        tokio::time::timeout(
            Duration::from_secs(30),
            framing::write_encoded(stream.get_mut(), &encoded),
        )
        .await
        .map_err(|_| RuntimeError::State("slow local client timed out".into()))??;
        if let Ok(ServerResult::SecretReview(reply)) = &response.result
            && matches!(
                reply.as_ref(),
                secret_use::Reply::Receive { .. } | secret_use::Reply::ReceiveAnswer { .. }
            )
        {
            // Never resume JSON decoding after an incomplete exchange.
            if review_peer.current(stream.get_ref()).is_none()
                || !stream.buffer().is_empty()
                || !secret_review::receive(
                    &secrets,
                    stream.get_mut(),
                    &review_peer,
                    &admission,
                    #[cfg(any(test, feature = "native-secrets"))]
                    &evidence,
                    reply,
                )
                .await
            {
                return Ok(());
            }
        }
        if let Ok(ServerResult::SecretReview(reply)) = &response.result
            && let secret_use::Reply::ReceiveNative { batch } = reply.as_ref()
            && (review_peer.current(stream.get_ref()).is_none()
                || !stream.buffer().is_empty()
                || !secret_review::receive_batch(
                    &secrets,
                    stream.get_mut(),
                    &review_peer,
                    &admission,
                    #[cfg(any(test, feature = "native-secrets"))]
                    &evidence,
                    batch,
                )
                .await)
        {
            return Ok(());
        }
        if let Some(written) = written {
            let _ = written.send(());
        }
        if let Some(delivery) = delivery {
            delivery.deliver();
        }
    }
}

/// A patch the daemon cannot read, such as one in a blob file that lost its
/// private permissions, is the daemon's failure, never the request's: a
/// client takes `InvalidRequest` to mean the daemon is too old to send
/// patches at all.
fn patch_error(error: quip_store::StoreError) -> ProtocolError {
    let code = match error.code() {
        ErrorCode::Busy => ErrorCode::Busy,
        _ => ErrorCode::Internal,
    };
    protocol(code, format!("the edit's patch could not be read: {error}"))
}

fn version_mismatch(version: u32) -> ProtocolError {
    ProtocolError::new(
        ErrorCode::VersionMismatch,
        format!(
            "protocol {version} is unsupported; daemon uses {PROTOCOL_VERSION}; upgrade client/daemon together"
        ),
    )
}

/// The reply to a request whose envelope this daemon can read but whose action
/// it cannot, as when the client is newer. Without an envelope there is no
/// request ID to answer, so the connection closes instead.
fn undecodable(frame: &[u8], error: &serde_json::Error) -> Option<ServerResponse> {
    #[derive(serde::Deserialize)]
    struct Envelope {
        version: u32,
        request_id: CommandId,
    }
    let envelope: Envelope = serde_json::from_slice(frame).ok()?;
    let result = if envelope.version != PROTOCOL_VERSION {
        version_mismatch(envelope.version)
    } else if secret_review::malformed(frame) {
        secret_review::denied()
    } else {
        let detail: String = error.to_string().escape_debug().take(256).collect();
        protocol(
            ErrorCode::InvalidRequest,
            format!(
                "the daemon cannot read this request ({detail}); if Quip was updated, run `quip restart` so the daemon matches this client"
            ),
        )
    };
    Some(ServerResponse {
        version: if envelope.version == LIFECYCLE_PROTOCOL_VERSION {
            LIFECYCLE_PROTOCOL_VERSION
        } else {
            PROTOCOL_VERSION
        },
        request_id: envelope.request_id,
        result: Err(result),
    })
}

fn mutation_session(action: &ClientAction) -> Option<SessionId> {
    match action {
        ClientAction::Execute(request)
        | ClientAction::StartTurn(request)
        | ClientAction::StartHeldTurn { request, .. } => match &request.command {
            // A create or fork reserves a destination. Check it under
            // the private chat lock at enqueue, returning a conflict
            // rather than asking the caller to bind to another chat.
            Command::BeginTurn { session_id, .. }
            | Command::RenameSession { session_id, .. }
            | Command::ArchiveSession { session_id, .. }
            | Command::UnarchiveSession { session_id, .. }
            | Command::AppendNode { session_id, .. }
            | Command::SetTreeLabel { session_id, .. }
            | Command::QueueInput { session_id, .. }
            | Command::QueueWorkspaceInput { session_id, .. }
            | Command::QueueGoalInput { session_id, .. }
            | Command::TakeQueuedInput { session_id, .. }
            | Command::TakeQueuedInputs { session_id, .. }
            | Command::TakePausedInputs { session_id, .. }
            | Command::NavigateTree { session_id, .. }
            | Command::SetChatTools { session_id, .. } => Some(*session_id),
            _ => None,
        },
        ClientAction::GetChatModels { session_id }
        | ClientAction::GetObserverSettings { session_id }
        | ClientAction::SetObserverSettings { session_id, .. }
        | ClientAction::CancelScheduledRetry { session_id }
        | ClientAction::CancelTimer { session_id, .. }
        | ClientAction::CancelWakeTimer { session_id, .. }
        | ClientAction::CancelActiveAgents { session_id, .. }
        | ClientAction::CheckProvider { session_id, .. }
        | ClientAction::ListExtensionCommands { session_id, .. } => Some(*session_id),
        ClientAction::SetChatModels(request) => Some(request.session_id),
        ClientAction::RunExtensionCommand(request) => Some(request.session_id),
        ClientAction::Mcp(request) => Some(request.session_id),
        ClientAction::ReloadSessionResources { session_id } => Some(*session_id),
        ClientAction::DeliverExternalMail(request) => Some(request.session_id),
        ClientAction::UserShell(action) => Some(action.scope().session_id),
        ClientAction::GoalCommand(request) => Some(request.session_id),
        ClientAction::AgentCommand(request) => Some(request.session_id),
        ClientAction::ClearAgentList { parent_id } => Some(*parent_id),
        ClientAction::DecideMemoryMigration { session_id, .. }
        | ClientAction::GentSecretDecision { session_id, .. } => Some(*session_id),
        ClientAction::SessionEnvironment(request) => match &request.command {
            Command::RefreshSessionEnvironment { session_id, .. }
            | Command::SetSessionCwdOverride { session_id, .. } => Some(*session_id),
            _ => None,
        },
        ClientAction::BranchSummary(action) => match action.as_ref() {
            BranchSummaryAction::Inspect(request)
            | BranchSummaryAction::Start(request)
            | BranchSummaryAction::Cancel(request) => Some(request.session_id),
        },
        ClientAction::Compact(action) => match action.as_ref() {
            CompactionAction::Start(request)
            | CompactionAction::Inspect(request)
            | CompactionAction::Cancel(request) => Some(request.session_id),
        },
        _ => None,
    }
}

fn unsupported_ephemeral(action: &ClientAction) -> bool {
    match action {
        ClientAction::StartFirstTurn(_)
        | ClientAction::StartFirstGoal(_)
        | ClientAction::StartFirstShell(_)
        | ClientAction::CancelFirstShell(_)
        | ClientAction::GoalCommand(_)
        | ClientAction::AgentCommand(_)
        | ClientAction::ClearAgentList { .. }
        | ClientAction::DecideMemoryMigration { .. }
        | ClientAction::GetObserverSettings { .. }
        | ClientAction::SetObserverSettings { .. }
        | ClientAction::GentSecretDecision { .. }
        | ClientAction::DeliverExternalMail(_)
        | ClientAction::KillJob { .. }
        | ClientAction::CancelTimer { .. }
        | ClientAction::CancelWakeTimer { .. }
        | ClientAction::CancelActiveAgents { .. }
        | ClientAction::ReconcileEphemeralEffect { .. }
        | ClientAction::ListUncertainEphemeralEffects { .. }
        | ClientAction::SessionEnvironment(_) => true,
        // The launch lookup for `quip continue` requires an unbound connection.
        ClientAction::LatestSessionAt { .. }
        | ClientAction::ListActivity
        | ClientAction::MonitorEngine => true,
        ClientAction::Execute(request) => matches!(
            request.command,
            Command::CreateSession { .. }
                | Command::ForkSession { .. }
                | Command::SendMail { .. }
                | Command::QueueWorkspaceInput { .. }
        ),
        _ => false,
    }
}

fn actor_command(action: &ClientAction) -> bool {
    let ClientAction::Execute(request) = action else {
        return false;
    };
    matches!(
        &request.command,
        Command::BeginTurn { .. }
            | Command::BeginRun { .. }
            | Command::BeginGoalContinuation { .. }
            | Command::ResumeRun { .. }
            | Command::RequestRunPause { .. }
            | Command::RequestRunStopPause { .. }
            | Command::SetRunState { .. }
            | Command::RecordModelRetry { .. }
            | Command::PrepareTool { .. }
            | Command::StartTool { .. }
            | Command::BindToolProcess { .. }
            | Command::SettleTool { .. }
            | Command::SettleToolAndAppend { .. }
            | Command::MarkToolUncertain { .. }
            | Command::AppendNode { lease: Some(_), .. }
            | Command::SendMail { lease: Some(_), .. }
    )
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;

/// Reads whose answer depends on whether the engine runs and on the agent
/// mail settings.
fn reads_mail_state(action: &ClientAction) -> bool {
    matches!(
        action,
        ClientAction::ReadAgentInbox { .. }
            | ClientAction::GetMailboxSummary { .. }
            | ClientAction::GetSessionCard { .. }
    )
}

fn dispatch(
    store: &mut Store,
    blobs: &BlobStore,
    view: quip_store::MailView,
    saved_input: bool,
    action: ClientAction,
) -> std::result::Result<ServerResult, quip_store::StoreError> {
    Ok(match action {
        ClientAction::GetObserverSettings { session_id } => {
            ServerResult::ObserverSettings(store.observer_settings(session_id)?)
        }
        ClientAction::SetObserverSettings {
            session_id,
            settings,
        } => ServerResult::ObserverSettings(store.set_observer_settings(session_id, settings)?),
        ClientAction::GetQueuedDraft {
            session_id,
            branch_id,
            draft,
        } => ServerResult::QueuedDraft(store.queued_draft(session_id, branch_id, draft)?),
        ClientAction::GetQueuedInputs {
            session_id,
            branch_id,
        } => ServerResult::QueuedInputs(store.queued_inputs(session_id, branch_id)?),
        ClientAction::Status => ServerResult::Status {
            journal_version: JOURNAL_VERSION,
            last_event: store.last_event_sequence()?,
            daemon_pid: std::process::id(),
        },
        ClientAction::ListUncertainEphemeralEffects { after, limit } => {
            ServerResult::UncertainEphemeralEffects(
                store.uncertain_ephemeral_effects(after, limit)?,
            )
        }
        ClientAction::ReconcileEphemeralEffect {
            run_id,
            tool_id,
            is_error,
        } => {
            store.reconcile_ephemeral_effect(run_id, tool_id, is_error)?;
            ServerResult::EphemeralEffectReconciled {
                run_id,
                tool_id,
                is_error,
            }
        }
        ClientAction::Execute(command) => {
            if matches!(command.command, Command::BeginTurn { .. }) {
                return Err(quip_store::StoreError::Invalid(
                    "begin_turn requires start_turn execution control".into(),
                ));
            }
            if matches!(command.command, Command::BeginGoalContinuation { .. }) {
                return Err(quip_store::StoreError::Invalid(
                    "goal continuation requires the goal scheduler".into(),
                ));
            }
            // The snapshot file and directory must be checked before these
            // commit, which a plain journal command cannot do.
            if matches!(
                command.command,
                Command::RefreshSessionEnvironment { .. } | Command::SetSessionCwdOverride { .. }
            ) {
                return Err(quip_store::StoreError::Invalid(
                    "environment refreshes and directory overrides use the session environment request, which checks the snapshot and directory first".into(),
                ));
            }
            if saved_input && matches!(command.command, Command::QueueInput { .. }) {
                return Ok(ServerResult::Command(Box::new(
                    store.queue_saved_input(&command, now_ms())?,
                )));
            }
            if matches!(command.command, Command::ArchiveSession { .. }) {
                return Ok(ServerResult::Command(Box::new(
                    crate::execution::goals::archive_session(store, blobs, &command)?,
                )));
            }
            ServerResult::Command(Box::new(store.execute(&command, now_ms())?))
        }
        // Reached on a daemon without execution, after the connection
        // checked the snapshot and directory.
        ClientAction::SessionEnvironment(command) => {
            ServerResult::Command(Box::new(store.execute(&command, now_ms())?))
        }
        ClientAction::SecretReview(_)
        | ClientAction::OpenEphemeral { .. }
        | ClientAction::OpenAnonymous { .. }
        | ClientAction::BindSession { .. }
        | ClientAction::BindEphemeral { .. }
        | ClientAction::PreviewUpdate { .. }
        | ClientAction::ListEphemeral
        | ClientAction::Lifecycle(_)
        | ClientAction::Engine(_)
        | ClientAction::MonitorEngine
        | ClientAction::Capacity(_)
        | ClientAction::Models(_)
        | ClientAction::StartTurn(_)
        | ClientAction::StartFirstTurn(_)
        | ClientAction::StartFirstGoal(_)
        | ClientAction::StartFirstShell(_)
        | ClientAction::CancelFirstShell(_)
        | ClientAction::StartHeldTurn { .. }
        | ClientAction::ResumeTurn(_)
        | ClientAction::CancelTurn(_)
        | ClientAction::CancelScheduledRetry { .. }
        | ClientAction::GetMcpStatus
        | ClientAction::GetExtensionStatus
        | ClientAction::ListExtensionCommands { .. }
        | ClientAction::RunExtensionCommand(_)
        | ClientAction::GetChatModels { .. }
        | ClientAction::SetChatModels(_)
        | ClientAction::ListChatModels
        | ClientAction::CheckProvider { .. }
        | ClientAction::GoalCommand(_)
        | ClientAction::AgentCommand(_)
        | ClientAction::DecideMemoryMigration { .. }
        | ClientAction::GentSecretDecision { .. }
        | ClientAction::KillJob { .. }
        | ClientAction::Mcp(_)
        | ClientAction::DeliverExternalMail(_) => {
            return Err(quip_store::StoreError::Invalid(
                "execution control requires the supervisor".into(),
            ));
        }
        ClientAction::UserShell(action) => {
            let record = match *action {
                UserShellAction::Active(_) => None,
                UserShellAction::Inspect { scope, id } | UserShellAction::Cancel { scope, id } => {
                    store.inspect_user_shell(scope, id)?
                }
                UserShellAction::Start(_) => {
                    return Err(quip_store::StoreError::Invalid(
                        "shell execution requires the daemon execution supervisor".into(),
                    ));
                }
            };
            ServerResult::UserShell(record.map(Box::new))
        }
        ClientAction::BranchSummary(action) => {
            let request = match *action {
                BranchSummaryAction::Inspect(request) | BranchSummaryAction::Cancel(request) => {
                    request
                }
                BranchSummaryAction::Start(_) => {
                    return Err(quip_store::StoreError::Invalid(
                        "daemon has no configured inference endpoint for branch summaries".into(),
                    ));
                }
            };
            let status = store
                .replay_branch_summary(&request)?
                .map_or(BranchSummaryStatus::Interrupted, |session| {
                    BranchSummaryStatus::Completed(Box::new(session))
                });
            ServerResult::BranchSummary(status)
        }
        ClientAction::Compact(action) => {
            let request = match *action {
                CompactionAction::Inspect(request) | CompactionAction::Cancel(request) => request,
                CompactionAction::Start(_) => {
                    return Err(quip_store::StoreError::Invalid(
                        "daemon has no configured inference endpoint for compaction".into(),
                    ));
                }
            };
            ServerResult::Compaction(
                store
                    .replay_compaction(&request)?
                    .unwrap_or(CompactionStatus::Interrupted),
            )
        }
        ClientAction::GetRun { run_id } => ServerResult::Run(store.get_run(run_id)?),
        ClientAction::GetGoal {
            session_id,
            goal_id,
        } => ServerResult::Goal(goals::get_goal(store, blobs, session_id, goal_id)?.map(Box::new)),
        ClientAction::ListGoals {
            session_id,
            after,
            limit,
        } => ServerResult::Goals(store.list_goals(session_id, after, limit)?),
        ClientAction::GetAgent { agent_id } => {
            ServerResult::Agent(Box::new(store.get_agent(agent_id)?))
        }
        ClientAction::ListAgents {
            parent_id,
            after,
            limit,
            ..
        } => ServerResult::Agents(store.list_agents(parent_id, after, limit)?),
        ClientAction::ReadAgentInbox {
            session_id,
            after,
            limit,
            unread_only,
            newest_first,
            before,
        } => ServerResult::AgentInbox(store.agent_inbox_page(
            session_id,
            quip_store::InboxQuery {
                after,
                before,
                limit,
                unread_only,
                newest_first,
            },
            view,
            now_ms(),
        )?),
        ClientAction::CancelTimer {
            session_id,
            invocation,
        } => ServerResult::TimerCancelled(store.cancel_timer(session_id, invocation)?),
        ClientAction::CancelWakeTimer {
            session_id,
            invocation,
        } => ServerResult::WakeTimerCancelled(store.cancel_wake_timer(session_id, invocation)?),
        ClientAction::CancelActiveAgents {
            session_id,
            assignments,
        } => ServerResult::ActiveAgentsCancelled(store.cancel_active_agents(
            session_id,
            &assignments,
            now_ms(),
        )?),
        ClientAction::GetMailboxSummary { session_id, .. } => ServerResult::MailboxSummary(
            Box::new(store.mailbox_summary(session_id, view, now_ms())?),
        ),
        ClientAction::ListJobs { session_id } => {
            ServerResult::Jobs(store.running_jobs(session_id)?)
        }
        ClientAction::GetActiveRun { session_id } => {
            ServerResult::ActiveRun(store.active_run(session_id)?)
        }
        ClientAction::GetRunOrigin { run_id } => ServerResult::RunOrigin(store.run_origin(run_id)?),
        ClientAction::GetSessionCard { session_id } => {
            let mut card = store.session_card(session_id)?;
            card.goal = goals::session_card_goal(store, blobs, session_id)?;
            card.mail = store.mail_badges(session_id, view, now_ms())?;
            ServerResult::SessionCard(card)
        }
        ClientAction::GetGoalCard { session_id } => {
            ServerResult::GoalCard(goals::session_card_goal(store, blobs, session_id)?)
        }
        ClientAction::SetLaunchResources(_)
        | ClientAction::InspectPrompt { .. }
        | ClientAction::GetSessionResources { .. }
        | ClientAction::ExpandPromptTemplate { .. }
        | ClientAction::ReloadSessionResources { .. } => {
            return Err(quip_store::StoreError::Invalid(
                "text resources are supplied by the runtime".into(),
            ));
        }
        ClientAction::GetProjectTrust { .. } | ClientAction::SetProjectTrust(_) => {
            return Err(quip_store::StoreError::Invalid(
                "project trust is supplied by the runtime".into(),
            ));
        }
        ClientAction::GetDisplayProfile => {
            return Err(quip_store::StoreError::Invalid(
                "display profile is supplied by the runtime".into(),
            ));
        }
        ClientAction::SessionTransfer(_) => {
            return Err(quip_store::StoreError::Invalid(
                "session transfers belong to a connection".into(),
            ));
        }
        ClientAction::Environments(_) => {
            return Err(quip_store::StoreError::Invalid(
                "environment snapshot requests belong to a connection".into(),
            ));
        }
        ClientAction::ListRuns {
            session_id,
            after,
            limit,
        } => ServerResult::Runs(store.list_runs(session_id, after, limit)?),
        ClientAction::GetTool { tool_id } => ServerResult::Tool(store.get_tool(tool_id)?),
        ClientAction::ListRunTools {
            run_id,
            after,
            limit,
        } => ServerResult::Tools(store.list_run_tools(run_id, after, limit)?),
        ClientAction::GetToolSummaries {
            session_id,
            call_ids,
        } => {
            let (summaries, more) = store.tool_summaries(session_id, &call_ids)?;
            ServerResult::ToolSummaries { summaries, more }
        }
        ClientAction::ListActivity => ServerResult::Activity(store.list_activity()?),
        ClientAction::ListSessions { limit } => ServerResult::Sessions(store.list_sessions(limit)?),
        ClientAction::ListSessionPage { before, limit } => {
            ServerResult::Sessions(store.list_sessions_page(before, limit)?)
        }
        ClientAction::ListArchivedSessions { before, limit } => {
            ServerResult::Sessions(store.list_archived_sessions_page(before, limit)?)
        }
        ClientAction::SteerTurn(_)
        | ClientAction::GetTurnPreview { .. }
        | ClientAction::InspectTurnPreview { .. }
        | ClientAction::GetTurnPhase { .. }
        | ClientAction::WaitEvents { .. }
        | ClientAction::ReadContext { .. }
        | ClientAction::GetSessionStats { .. }
        | ClientAction::PollAnonymousStats { .. }
        | ClientAction::ListSessionCards { .. }
        | ClientAction::ReadBlob { .. }
        | ClientAction::ClearAgentList { .. }
        | ClientAction::GetToolPatch { .. }
        | ClientAction::StoreBlobPart { .. }
        | ClientAction::StoreImageBlob { .. }
        | ClientAction::StoreTextBlob { .. } => {
            return Err(quip_store::StoreError::Invalid(
                "ephemeral and blob queries must bypass the journal worker".into(),
            ));
        }
        ClientAction::GetSessionActivity {
            session_id,
            branch_id,
            after,
            ..
        } => {
            let (session, cursor, recount) =
                store.session_activity(session_id, branch_id, after)?;
            ServerResult::SessionActivity {
                session,
                cursor,
                recount,
                checkout: None,
            }
        }
        ClientAction::GetSession { session_id } => {
            ServerResult::Session(store.get_session(session_id)?)
        }
        ClientAction::GetChatTools { session_id } => {
            ServerResult::ChatTools(store.chat_tools(session_id)?)
        }
        ClientAction::ResolveSession { reference, cwd } => {
            ServerResult::SessionMatch(store.resolve_session(&reference, &cwd)?)
        }
        ClientAction::LatestSessionAt { cwd } => {
            ServerResult::SessionMatch(store.latest_session_at(&cwd)?)
        }
        ClientAction::GetBranch { branch_id } => ServerResult::Branch(store.get_branch(branch_id)?),
        ClientAction::ReadBranch {
            branch_id,
            before,
            limit,
            compact,
        } => {
            let nodes = store.read_branch(branch_id, before, limit)?;
            if compact {
                quip_types::BranchPage::reply(nodes)
            } else {
                ServerResult::Nodes(nodes)
            }
        }
        ClientAction::ReadBranchAfter {
            branch_id,
            after,
            limit,
        } => ServerResult::Nodes(store.read_branch_after(branch_id, after, limit)?),
        ClientAction::ReadSessionTree {
            session_id,
            after,
            limit,
        } => {
            ServerResult::SessionTree(Box::new(store.read_session_tree(session_id, after, limit)?))
        }
        ClientAction::GetSessionNode {
            session_id,
            node_id,
        } => ServerResult::SessionNode(Box::new(store.get_session_node(session_id, node_id)?)),
        ClientAction::ReadEvents { after, limit } => {
            ServerResult::Events(store.read_events(after, limit)?)
        }
        ClientAction::ReadMail {
            session_id,
            after,
            limit,
        } => ServerResult::Mail(store.read_mail(session_id, after, limit)?),
        ClientAction::GetMailbox { session_id } => {
            ServerResult::Mailbox(store.mailbox_cursor(session_id)?)
        }
        ClientAction::ReadSessionNodes {
            session_id,
            after,
            limit,
        } => ServerResult::SessionNodes(store.read_session_nodes(session_id, after, limit)?),
    })
}
