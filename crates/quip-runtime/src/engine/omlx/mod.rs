//! Managed subprocess adapter for the pinned Apple Silicon oMLX profile.
//!
//! Lifecycle methods act on a retained child handle. The listen address and
//! reported PID corroborate that child's identity during control requests.

mod config;
mod http;
mod managed;
mod probe;
pub mod provision;
mod verified_model;

#[cfg(test)]
pub(crate) mod tests;

pub(crate) use config::validate_preferences;
pub use config::{
    OmlxConfig, PreparedOmlx, maximum_instances_for_memory, maximum_instances_for_reserve,
};
pub(crate) use config::{capacity_preset_digest, output_tokens};
pub(crate) use managed::clean_cache;
#[cfg(test)]
pub(super) use managed::engine_lease;
#[cfg(target_os = "macos")]
pub use managed::exclude_existing_caches;
pub(super) use managed::settled_engine_lease;
pub(crate) use managed::{
    ChildLoad, ManagedInference, ManagedRoute, installed_models, plan_has_peers,
};
pub use managed::{
    ManagedOmlxPlan, clean_offline_cache, has_cache, maximum_instances,
    maximum_instances_with_reserve,
};
pub(crate) use probe::RowGuard;
pub use probe::{OmlxLoad, OmlxOracle};
#[cfg(any(
    all(test, target_os = "macos", target_arch = "aarch64"),
    feature = "test-fixtures"
))]
#[doc(hidden)]
pub use verified_model::sparse_verified_fixture;
pub use verified_model::{
    has_model_receipt, ready_model_path, record_verified_model, recover_migrated_models,
    reverify_model_for_setup, verified_model_path, verify_model_for_setup,
    verify_unregistered_model,
};

use super::residency::UnloadError;
pub(crate) use http::Control as LocalOmlxControl;
use http::{Control, UnloadAnswer};
use provision::Release;
use quip_models::EndpointConfig;
use rustix::{
    fs::{Mode, OFlags},
    process::{Pid, Signal, geteuid, kill_process},
};
use std::{
    fs::File,
    io,
    net::{Ipv4Addr, SocketAddrV4, TcpListener},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock},
    time::{sleep, timeout},
};

pub const OMLX_VERSION: &str = "0.8.9";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(120);
const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(250);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, thiserror::Error)]
pub enum OmlxError {
    #[error("managed oMLX requires native Apple Silicon macOS")]
    UnsupportedPlatform,
    #[error("{0}")]
    Invalid(&'static str),
    /// A file of the repository code the catalog reviewed for `model` no
    /// longer hashes to its pin, so staging refuses to let oMLX run it. The
    /// text is the state clients show, with the command that downloads the
    /// pinned file again.
    #[error(
        "{model}'s reviewed tokenizer code changed on disk; run quip model download {model} to \
         repair it"
    )]
    ReviewedCodeChanged { model: &'static str },
    #[error(
        "the verification receipt is stale for {model}. Run `quip models verify {model}` to recheck local files. Use `quip model download {model}` to repair missing or damaged files."
    )]
    StaleReceipt { model: &'static str },
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("could not encode the managed oMLX profile")]
    Json(#[from] serde_json::Error),
    #[error("oMLX did not respond to its local control request")]
    Unreachable,
    #[error("oMLX is still starting")]
    Starting,
    #[error("oMLX returned incomplete or invalid control data")]
    InvalidStatus,
    #[error("the oMLX listener does not belong to this managed child")]
    ForeignListener,
    #[error("could not verify which process owns the managed oMLX listener")]
    ListenerUnverified,
    #[error("the managed oMLX listen address is already in use")]
    AddressInUse,
    #[error("a previously owned oMLX process still holds the engine lease")]
    PreviousEngineAlive,
    #[error("the server does not report the pinned oMLX version")]
    VersionMismatch,
    #[error(
        "{model} needs oMLX {OMLX_VERSION}. Run `quip setup --model {model}` to upgrade the managed engine."
    )]
    UpgradeRequired { model: &'static str },
    #[error("oMLX did not report all configured model aliases")]
    MissingAliases,
    #[error("oMLX exited while starting")]
    StartupExit,
    #[error("timed out waiting for the managed oMLX child to become ready")]
    StartupTimeout,
    #[error("inference admission is closed")]
    AdmissionClosed,
    #[error("oMLX has admitted, active, queued, or loading inference")]
    Busy,
    /// oMLX answered an unload with a status that is neither success nor a
    /// wait, such as a key its admin routes reject.
    #[error("oMLX refused to unload the model (HTTP {0})")]
    UnloadRefused(u16),
    #[error("timed out stopping the managed oMLX child")]
    ShutdownTimeout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct OmlxStatus {
    pub pid: u32,
    pub discovered_models: u32,
    pub loaded_models: u32,
    pub loading_models: u32,
    pub active_requests: u64,
    pub queued_requests: u64,
    /// Backend model-pool accounting, excluding other process memory.
    pub accounted_model_bytes: u64,
}

impl OmlxStatus {
    pub fn is_idle(self) -> bool {
        self.active_requests == 0 && self.queued_requests == 0 && self.loading_models == 0
    }
}

struct AdmissionState {
    pid: u32,
    release: Release,
    limits: config::LaunchLimits,
    open: AtomicBool,
    transition: Arc<RwLock<()>>,
    address: SocketAddrV4,
    api_key: String,
    aliases: Vec<String>,
    /// The catalog model each alias serves, in the same order.
    models: Vec<String>,
    /// The instance directory of each alias, which oMLX's admin routes name
    /// the model by, in the same order.
    directories: Vec<String>,
}

/// Use one lease for the entire model operation, including any queued work,
/// token counting, or compaction requests that must prevent a normal stop.
#[derive(Clone)]
pub struct OmlxAdmission(Arc<AdmissionState>);

pub struct OmlxLease {
    _guard: OwnedRwLockReadGuard<()>,
    admission: OmlxAdmission,
    slot: usize,
}

impl OmlxAdmission {
    /// Probe and production must agree on the process and on every
    /// dimension of a fixed launch before using its row evidence.
    fn matches_rows(&self, pid: u32, rows: crate::capacity::elastic::rows_check::Rows) -> bool {
        let state = &self.0;
        pid != 0
            && pid == state.pid
            && state.open.load(Ordering::Acquire)
            && state.aliases.len() == 1
            && state.models.len() == 1
            && state.directories.len() == 1
            && state.limits.scheduler == u32::from(rows.count)
            && matches!(state.limits.windows.as_slice(), [window] if u64::from(*window) == rows.window)
    }

    pub fn aliases(&self) -> &[String] {
        &self.0.aliases
    }

    /// The catalog model each alias serves, in the order of
    /// [`Self::aliases`].
    pub fn models(&self) -> &[String] {
        &self.0.models
    }

    /// What unloads a model of this generation: oMLX's admin route for each
    /// of its instance directories, with the generation's key.
    pub(crate) fn unloader(&self) -> Result<OmlxUnloader, OmlxError> {
        Ok(OmlxUnloader {
            control: Control::for_release(self.0.address, Some(&self.0.api_key), self.0.release)?,
            admission: self.clone(),
        })
    }

    pub fn try_acquire(&self, slot: usize) -> Result<OmlxLease, OmlxError> {
        if slot >= self.0.aliases.len() {
            return Err(OmlxError::Invalid("oMLX slot does not exist"));
        }
        let guard = self
            .0
            .transition
            .clone()
            .try_read_owned()
            .map_err(|_| OmlxError::AdmissionClosed)?;
        if !self.0.open.load(Ordering::Acquire) {
            return Err(OmlxError::AdmissionClosed);
        }
        Ok(OmlxLease {
            _guard: guard,
            admission: self.clone(),
            slot,
        })
    }
}

impl OmlxLease {
    pub fn alias(&self) -> &str {
        &self.admission.0.aliases[self.slot]
    }

    /// Construct a transport using this lease's endpoint and private key.
    /// Keep the lease alive until the reply stream or token count settles.
    pub fn endpoint_config(&self) -> quip_models::Result<EndpointConfig> {
        let address = self.admission.0.address;
        EndpointConfig::new(&format!("http://{address}/v1/chat/completions"))?
            .with_api_key(&self.admission.0.api_key)
            .with_tokenizer_endpoint(&format!("http://{address}/v1/tokenize"))
    }
}

/// Own this handle for the lifetime of the daemon. Drop is emergency cleanup.
/// Use `stop(false)` for an idle-checked shutdown.
pub struct OmlxEngine {
    pub(crate) stores:
        std::collections::BTreeMap<&'static str, crate::engine::weight_removal::Serving>,
    child: Child,
    pid: u32,
    control: Control,
    admission: OmlxAdmission,
    /// A capacity probe engine's claim on its probe, kept until the server
    /// has exited.
    probe: Option<crate::engine::ProbeEngineClaim>,
}

pub(crate) struct OmlxShutdownPermit(OwnedRwLockWriteGuard<()>);

/// Unloads one model of a generation explicitly, so the next model loads
/// into the memory it held instead of beside it.
pub(crate) struct OmlxUnloader {
    control: Control,
    admission: OmlxAdmission,
}

impl OmlxUnloader {
    /// Unload every instance of `model`, and answer once oMLX has freed all
    /// of them. An instance oMLX does not have loaded is already unloaded,
    /// and a stopping or stopped engine holds no model.
    pub(crate) async fn unload(&self, model: &str) -> Result<(), UnloadError> {
        let state = &self.admission.0;
        // A stopping engine unloads everything; the lease keeps it from
        // stopping while the request is sent.
        let Ok(_lease) = state.transition.clone().try_read_owned() else {
            return Ok(());
        };
        if !state.open.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut pending = None;
        for (served, directory) in state.models.iter().zip(&state.directories) {
            if served == model {
                match self.control.unload(directory).await {
                    Ok(UnloadAnswer::Freed) => {}
                    Ok(UnloadAnswer::Pending(reason)) => pending = Some(reason),
                    Err(error) => return Err(UnloadError::Failed(error.to_string())),
                }
            }
        }
        pending.map_or(Ok(()), |reason| Err(UnloadError::Pending(reason.into())))
    }
}

impl PreparedOmlx {
    /// Start a dedicated pinned oMLX from an explicitly provisioned virtualenv.
    /// The Python path is kept as supplied so a venv's executable symlink keeps
    /// its intended package environment.
    pub async fn launch(&self, python: &Path) -> Result<OmlxEngine, OmlxError> {
        self.launch_with_lease(python, None, &[]).await
    }

    pub(super) async fn launch_with_lease(
        &self,
        python: &Path,
        process_lease: Option<File>,
        stores: &[&crate::engine::weight_removal::Serving],
    ) -> Result<OmlxEngine, OmlxError> {
        self.spawn_with_lease(python, process_lease, stores)?
            .complete_start(STARTUP_TIMEOUT)
            .await
    }

    fn spawn_with_lease(
        &self,
        python: &Path,
        process_lease: Option<File>,
        stores: &[&crate::engine::weight_removal::Serving],
    ) -> Result<OmlxEngine, OmlxError> {
        if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            return Err(OmlxError::UnsupportedPlatform);
        }
        let release = Release::configured(python);
        let mut command = self.command(python, release)?;
        if let Some(lease) = process_lease {
            // Python sees EOF on the empty file. The inherited descriptor keeps
            // the engine lease held if the parent dies before reaping the child.
            command.stdin(Stdio::from(lease));
        }
        OmlxEngine::spawn(self, command, stores, release)
    }

    fn command(&self, python: &Path, release: Release) -> Result<Command, OmlxError> {
        for model in &self.models {
            let entry = quip_models::catalog::catalog_entry(model)
                .ok_or(OmlxError::Invalid("unknown oMLX catalog model"))?;
            release.check_model(entry)?;
        }
        let bin = python
            .parent()
            .filter(|path| path.is_absolute())
            .ok_or(OmlxError::Invalid("oMLX Python needs an absolute path"))?;
        check_python(python)?;
        let path = std::env::join_paths([bin, Path::new("/usr/bin"), Path::new("/bin")])
            .map_err(|_| OmlxError::Invalid("unsupported oMLX Python directory"))?;
        let log = open_log(&self.base)?;
        let mut command = Command::new(python);
        command
            .args(["-I", "-B", "-u", "-c", release.launcher(), "serve"])
            .arg("--base-path")
            .arg(&self.base)
            .arg("--model-dir")
            .arg(&self.model_directory)
            .args(["--host", "127.0.0.1", "--port"])
            .arg(self.port.to_string())
            .arg("--no-hf-cache")
            .current_dir(&self.base)
            .env_clear()
            .env("HOME", &self.base)
            .env("PATH", path)
            .env("HF_HUB_OFFLINE", "1")
            .env("TOKENIZERS_PARALLELISM", "false")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log));
        Ok(command)
    }
}

impl OmlxEngine {
    #[cfg(test)]
    async fn start(
        prepared: &PreparedOmlx,
        command: Command,
        startup_timeout: Duration,
        stores: &[&crate::engine::weight_removal::Serving],
    ) -> Result<Self, OmlxError> {
        Self::spawn(prepared, command, stores, Release::Current)?
            .complete_start(startup_timeout)
            .await
    }

    fn spawn(
        prepared: &PreparedOmlx,
        mut command: Command,
        stores: &[&crate::engine::weight_removal::Serving],
        release: Release,
    ) -> Result<Self, OmlxError> {
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, prepared.port.get());
        match TcpListener::bind(address) {
            Ok(probe) => drop(probe),
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                return Err(OmlxError::AddressInUse);
            }
            Err(error) => return Err(error.into()),
        }
        let control = Control::for_release(address, Some(&prepared.api_key), release)?;
        let child = crate::engine::weight_removal::Serving::spawn(
            command.kill_on_drop(true),
            stores.iter().copied(),
        )?;
        let pid = child.id().ok_or(OmlxError::StartupExit)?;
        Ok(Self {
            child,
            pid,
            control,
            admission: OmlxAdmission(Arc::new(AdmissionState {
                pid,
                release,
                limits: prepared.limits.clone(),
                open: AtomicBool::new(false),
                transition: Arc::new(RwLock::new(())),
                address,
                api_key: prepared.api_key.clone(),
                aliases: prepared.aliases.clone(),
                models: prepared.models.clone(),
                directories: prepared.directories.clone(),
            })),
            stores: Default::default(),
            probe: None,
        })
    }

    async fn complete_start(mut self, startup_timeout: Duration) -> Result<Self, OmlxError> {
        if let Err(error) = self.activate(startup_timeout).await {
            // A rejected activation finishes reaping before returning so a
            // caller can stage a replacement without an old child starting up.
            timeout(SHUTDOWN_TIMEOUT, self.child.kill())
                .await
                .map_err(|_| OmlxError::ShutdownTimeout)??;
            return Err(error);
        }
        Ok(self)
    }

    /// A daemon probe records the process before waiting. On any error the
    /// controller still owns the child and performs a checked stop.
    pub(in crate::engine) async fn wait_ready(&mut self) -> Result<(), OmlxError> {
        self.activate(STARTUP_TIMEOUT).await
    }

    async fn activate(&mut self, startup_timeout: Duration) -> Result<(), OmlxError> {
        timeout(startup_timeout, self.wait_until_ready())
            .await
            .map_err(|_| OmlxError::StartupTimeout)??;
        self.admission.0.open.store(true, Ordering::Release);
        Ok(())
    }

    async fn wait_until_ready(&mut self) -> Result<(), OmlxError> {
        loop {
            match self.status().await {
                Ok(Some(status)) => {
                    if status.discovered_models != self.admission.aliases().len() as u32 {
                        return Err(OmlxError::MissingAliases);
                    }
                    self.control.check_aliases(self.admission.aliases()).await?;
                    return self
                        .check_live()
                        .and_then(|running| running.then_some(()).ok_or(OmlxError::StartupExit));
                }
                Ok(None) => return Err(OmlxError::StartupExit),
                Err(OmlxError::Unreachable | OmlxError::Starting) => {
                    sleep(STARTUP_POLL_INTERVAL).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Only a retained probe generation can supply the row client.
    /// Several catalog entries share their first alias.
    pub(in crate::engine) fn row_oracle(
        &self,
        model: &str,
        rows: crate::capacity::elastic::rows_check::Rows,
    ) -> Option<OmlxOracle> {
        if self.probe.is_none()
            || !self.admission.matches_rows(self.pid, rows)
            || self.admission.models()[0] != model
        {
            return None;
        }
        OmlxOracle::new(self).ok()
    }

    pub fn admission(&self) -> OmlxAdmission {
        self.admission.clone()
    }

    /// The server's process ID.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub(crate) async fn wait_for_exit(&mut self) -> Result<(), OmlxError> {
        let result = self.child.wait().await;
        self.exited();
        result?;
        Ok(())
    }

    /// The server has exited and been reaped: close admission, and give a
    /// probe engine's claim back so the probe may start the next engine.
    fn exited(&mut self) {
        self.admission.0.open.store(false, Ordering::Release);
        self.probe = None;
    }

    /// Read status without issuing a model request or affecting idle unload.
    pub async fn status(&mut self) -> Result<Option<OmlxStatus>, OmlxError> {
        if !self.check_live()? {
            return Ok(None);
        }
        let status = self.control.inspect(self.pid).await;
        self.check_live()?.then_some(status).transpose()
    }

    pub async fn stop(&mut self, force: bool) -> Result<(), OmlxError> {
        if force {
            self.terminate(true).await
        } else {
            let permit = self.prepare_stop().await?;
            self.stop_prepared(permit).await
        }
    }

    pub(crate) async fn prepare_stop(&mut self) -> Result<OmlxShutdownPermit, OmlxError> {
        let gate = self.admission.0.transition.clone();
        let guard = gate.try_write_owned().map_err(|_| OmlxError::Busy)?;
        if self.status().await?.is_some_and(|status| !status.is_idle()) {
            return Err(OmlxError::Busy);
        }
        Ok(OmlxShutdownPermit(guard))
    }

    pub(crate) async fn stop_prepared(
        &mut self,
        OmlxShutdownPermit(_guard): OmlxShutdownPermit,
    ) -> Result<(), OmlxError> {
        self.terminate(false).await
    }

    async fn terminate(&mut self, force: bool) -> Result<(), OmlxError> {
        self.admission.0.open.store(false, Ordering::Release);
        if !self.check_live()? {
            return Ok(());
        }
        // No other code can reap this child. If it exits now, its PID cannot
        // recycle until the owned Child handle observes termination.
        let pid = i32::try_from(self.pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or(OmlxError::Invalid("invalid owned oMLX process ID"))?;
        match kill_process(pid, Signal::TERM) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => {}
            Err(error) => return Err(io::Error::from(error).into()),
        }
        match timeout(SHUTDOWN_TIMEOUT, self.child.wait()).await {
            Ok(result) => {
                result?;
                self.exited();
                Ok(())
            }
            Err(_) if force => {
                self.child.start_kill()?;
                timeout(SHUTDOWN_TIMEOUT, self.child.wait())
                    .await
                    .map_err(|_| OmlxError::ShutdownTimeout)??;
                self.exited();
                Ok(())
            }
            Err(_) => Err(OmlxError::ShutdownTimeout),
        }
    }

    fn check_live(&mut self) -> Result<bool, OmlxError> {
        let running = self.child.try_wait()?.is_none();
        if !running {
            self.exited();
        }
        Ok(running)
    }
}

fn check_python(path: &Path) -> Result<(), OmlxError> {
    if !path.is_absolute() {
        return Err(OmlxError::Invalid("oMLX Python needs an absolute path"));
    }
    let metadata = path.metadata()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return Err(OmlxError::Invalid("oMLX Python is not an executable file"));
    }
    Ok(())
}

impl Drop for OmlxEngine {
    fn drop(&mut self) {
        self.admission.0.open.store(false, Ordering::Release);
    }
}

fn open_log(base: &Path) -> Result<File, OmlxError> {
    let log = File::from(
        rustix::fs::open(
            base.join("omlx.log"),
            OFlags::WRONLY
                | OFlags::APPEND
                | OFlags::CREATE
                | OFlags::NOFOLLOW
                | OFlags::CLOEXEC
                | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(io::Error::from)?,
    );
    let metadata = log.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != geteuid().as_raw()
        || metadata.permissions().mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(OmlxError::Invalid("oMLX log is not an owner-only file"));
    }
    Ok(log)
}
