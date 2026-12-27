//! Owned user-service registration and lifecycle control. External inference
//! endpoints are never stopped or adopted by these adapters.

mod chat_import;
mod cutover;
mod format;
mod legacy;
mod lifecycle;
mod linger;
mod manager;
mod ownership;
mod registration;
mod review;
mod runner;
mod setup;
#[cfg(test)]
mod tests;
mod update;

pub use chat_import::{ChatImportFailure, ChatImportReceipt, ChatImportReport};
pub use cutover::MigrationRollbackReport;
pub use lifecycle::{LifecycleControl, LifecycleFuture};
pub use linger::{ENABLE_LINGER_COMMAND, Linger, SHOW_LINGER_COMMAND, linger};
pub use review::InstalledDaemon;
#[cfg(any(test, feature = "native-secrets"))]
pub use review::client::InstalledClient;
#[cfg(all(
    test,
    feature = "review-fixtures",
    any(target_os = "linux", target_os = "macos")
))]
pub(crate) use review::client::tests::installed::mounted;
pub use runner::{
    CommandFuture, CommandOutput, CommandRunner, ManagerCommand, SystemCommandRunner,
};
pub(crate) use update::guard_queue_write;
pub use update::handover::{
    DrainAction, DrainRecovery, DrainRequest, DrainResponse, DrainUnpin, RecoveryKind,
    drain_pending,
};
pub(crate) use update::handover::{migration_entry, settings_reserved};
pub use update::updated_client;

use crate::RuntimePaths;
pub(crate) use format::BACKGROUND;
#[cfg(test)]
pub(crate) use format::fixture as registration_fixture;
pub(crate) use manager::remove_stale_registration;
use ownership::{Layout, Manifest, Registration, RegistrationFile};
pub(crate) use ownership::{manifest_binding, registration_name, service_id, unit_directory};
use quip_types::*;
pub(crate) use registration::{directory_binding, registered_service};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

pub(crate) struct CapacityChangeLock {
    _guard: ownership::OperationLock,
}

/// A foreground daemon may have no registration. Use the same short,
/// nonblocking exclusion as setup and update before publishing a plan.
pub(crate) fn lock_capacity_change(config: &Path) -> ServiceResult<CapacityChangeLock> {
    let directory = config.join("service");
    let guard = ownership::lock_capacity_directory(&directory)?;
    for record in ["setup.json", "update.json", ownership::CHAT_IMPORT_RECORD] {
        match directory.join(record).symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
            Ok(_) => {
                return Err(ServiceError::Busy(
                    "finish the pending service operation before changing capacity".into(),
                ));
            }
        }
    }
    Ok(CapacityChangeLock { _guard: guard })
}

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("invalid service manifest: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid service configuration: {0}")]
    Invalid(String),
    #[error("service ownership check failed: {0}")]
    Ownership(String),
    #[error("service is busy: {0}")]
    Busy(String),
    #[error("service manager request timed out; its outcome must be inspected")]
    ManagerTimeout,
    #[error("service manager output exceeded its limit")]
    ManagerOutputLimit,
    #[error("service manager is transitioning: {0}")]
    ManagerTransition(String),
    #[error("service manager {operation} failed with exit status {code:?}")]
    ManagerCommand {
        operation: &'static str,
        code: Option<i32>,
    },
    #[error("service lifecycle request failed: {0}")]
    Lifecycle(String),
    #[error("the previous settings and service were restored after activation failed: {0}")]
    SettingsRestored(String),
    #[error("service operation requires recovery: {0}")]
    Degraded(String),
}

pub type ServiceResult<T> = Result<T, ServiceError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServicePlatform {
    Launchd,
    Systemd,
}

impl ServicePlatform {
    /// launchd on macOS, the systemd user manager elsewhere.
    pub(crate) fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Launchd
        } else {
            Self::Systemd
        }
    }
}

#[derive(Clone)]
pub struct ServiceSpec {
    pub platform: ServicePlatform,
    pub executable: PathBuf,
    pub home: PathBuf,
    pub paths: RuntimePaths,
    pub uid: u32,
}

impl ServiceSpec {
    pub fn for_current_user(
        paths: RuntimePaths,
        executable: PathBuf,
        home: PathBuf,
    ) -> ServiceResult<Self> {
        Ok(Self {
            platform: ServicePlatform::current(),
            executable: ownership::executable(&executable)?,
            home,
            paths,
            uid: rustix::process::geteuid().as_raw(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerState {
    Unloaded,
    Stopped,
    Running,
    /// Only explicit recovery can inspect the delay between systemd retries.
    Restarting,
}

#[derive(Clone, Debug, Serialize)]
pub struct ServiceStatus {
    pub service_id: String,
    pub platform: ServicePlatform,
    pub registration: PathBuf,
    pub installed: bool,
    pub executable: Option<PathBuf>,
    pub previous_executable: Option<PathBuf>,
    pub enabled: bool,
    pub inhibited: bool,
    pub manager_state: ManagerState,
    pub generation: u64,
    pub pending: Option<String>,
    pub daemon: Option<DaemonIdentity>,
}

pub struct ServiceManager {
    spec: ServiceSpec,
    runner: Arc<dyn CommandRunner>,
    lifecycle: Option<Arc<dyn LifecycleControl>>,
}

impl ServiceManager {
    pub fn new(mut spec: ServiceSpec, runner: Arc<dyn CommandRunner>) -> ServiceResult<Self> {
        spec.executable = ownership::executable(&spec.executable)?;
        if !spec.home.is_absolute()
            || !spec.paths.state.is_absolute()
            || !spec.paths.config.is_absolute()
        {
            return Err(ServiceError::Invalid(
                "service paths must be absolute".into(),
            ));
        }
        #[cfg(feature = "client")]
        let lifecycle: Option<Arc<dyn LifecycleControl>> = Some(Arc::new(
            lifecycle::SocketLifecycle::new(spec.paths.clone()),
        ));
        #[cfg(not(feature = "client"))]
        let lifecycle = None;
        Ok(Self {
            spec,
            runner,
            lifecycle,
        })
    }

    /// Inject lifecycle transport for isolated manager and crash-recovery tests.
    pub fn with_lifecycle(mut self, lifecycle: Arc<dyn LifecycleControl>) -> Self {
        self.lifecycle = Some(lifecycle);
        self
    }

    /// Whether systemd keeps this user's service running after logout. Returns
    /// `None` for launchd, which manages its own user sessions.
    pub async fn linger(&self) -> Option<Linger> {
        match self.spec.platform {
            ServicePlatform::Launchd => None,
            ServicePlatform::Systemd => {
                Some(linger(self.runner.as_ref(), self.spec.uid, &self.spec.home).await)
            }
        }
    }

    /// Install an owned registration, disabled and inhibited until explicit start.
    pub async fn install(&self) -> ServiceResult<ServiceStatus> {
        self.install_registration().await.map(|(status, _)| status)
    }

    /// Prepare the user manager for boot on a fresh CLI install. The service
    /// itself remains disabled until the user starts it.
    pub async fn install_with_linger(&self) -> ServiceResult<(ServiceStatus, Option<Linger>)> {
        let (status, first_install) = self.install_registration().await?;
        Ok((status, self.install_linger(first_install).await))
    }

    async fn install_registration(&self) -> ServiceResult<(ServiceStatus, bool)> {
        let layout = ownership::paths(&self.spec, true)?;
        let _lock = ownership::lock(&layout)?;
        update::require_no_update(&layout)?;
        setup::require_no_setup(&layout)?;
        chat_import::require_no_chat_import(&layout)?;
        cutover::require_no_rollback(&layout)?;
        self.install_inner(&layout).await
    }

    async fn install_inner(&self, layout: &Layout) -> ServiceResult<(ServiceStatus, bool)> {
        let old = ownership::read(layout)?;
        if let Some(old) = &old {
            ownership::check_registration(layout, old)?;
            if old.pending.is_some() {
                return Err(ServiceError::Degraded(
                    "finish or roll back the pending service operation before installing".into(),
                ));
            }
        } else if layout.identity.registration.is_symlink()
            || layout.identity.registration.try_exists()?
        {
            return Err(ServiceError::Ownership(
                "registration exists without this installation's manifest".into(),
            ));
        }
        let manager = self.inspect_manager(layout, old.as_ref()).await?;
        if manager.state != ManagerState::Unloaded && old.is_none() {
            return Err(ServiceError::Ownership(
                "service label is already registered without this installation's manifest".into(),
            ));
        }
        if manager.state == ManagerState::Running
            || self.live(layout, old.as_ref()).await?.is_some()
        {
            return Err(ServiceError::Busy(
                "stop the installed daemon before replacing its registration".into(),
            ));
        }
        let _offline = crate::StateGuard::acquire(&self.spec.paths)
            .map_err(|error| ServiceError::Busy(error.to_string()))?;
        ownership::prepare_logs(layout)?;
        let executable = ownership::stage_executable(layout, &self.spec.executable)?;
        let contents = Self::render_for(
            self.spec.platform,
            layout,
            &executable,
            manager.background(),
        )?;
        let current = Registration {
            executable,
            digest: ownership::hash(contents.as_bytes()),
            contents,
            installed: true,
            enabled: false,
            inhibited: true,
        };
        if old
            .as_ref()
            .is_some_and(|old| old.current.contents == current.contents)
        {
            return self
                .status_from(layout, old.as_ref().expect("existing manifest"))
                .await
                .map(|status| (status, false));
        }
        let mut manifest = Manifest {
            application: layout.name.as_str().into(),
            version: old.as_ref().map_or(1, |m| m.version),
            drained_generation: old.as_ref().and_then(|m| m.drained_generation),
            identity: layout.identity.clone(),
            generation: old
                .as_ref()
                .map_or(Some(1), |old| old.generation.checked_add(1))
                .ok_or_else(|| ServiceError::Invalid("service generation exhausted".into()))?,
            previous: old.as_ref().map(|old| old.current.clone()),
            current,
            pending: Some("installing".into()),
            shutdown_ticket: None,
            operation_before: None,
        };
        ownership::save(layout, &manifest)?;
        let result = async {
            // An unloaded registration cannot continue executing stale contents.
            if manager.state == ManagerState::Stopped {
                self.unload_manager(layout, old.as_ref().expect("owned loaded service"))
                    .await?;
            }
            ownership::activate_file(layout, &manifest.current, old.is_none())?;
            self.reload_manager(layout).await?;
            self.disable_manager(layout).await?;
            manifest.pending = None;
            ownership::save(layout, &manifest)?;
            self.status_from(layout, &manifest).await
        }
        .await;
        match result {
            Ok(status) => Ok((status, old.is_none())),
            Err(error) => {
                if let Err(rollback) = self.restore_install(layout, &manifest, old.as_ref()).await {
                    return Err(ServiceError::Degraded(format!(
                        "installation failed ({error}); rollback failed ({rollback})"
                    )));
                }
                Err(error)
            }
        }
    }

    pub async fn start(&self) -> ServiceResult<ServiceStatus> {
        let layout = ownership::paths(&self.spec, false)?;
        let _lock = ownership::lock(&layout)?;
        setup::require_no_setup(&layout)?;
        chat_import::require_no_chat_import(&layout)?;
        self.verify_cutover_start(&layout).await?;
        self.recover_interrupted_start(&layout).await?;
        update::require_no_update(&layout)?;
        let mut manifest = required(&layout)?;
        self.start_inner(&layout, &mut manifest).await
    }

    pub async fn stop(&self, force: bool) -> ServiceResult<ServiceStatus> {
        let layout = ownership::paths(&self.spec, false)?;
        let _lock = ownership::lock(&layout)?;
        update::require_no_update(&layout)?;
        setup::require_no_setup(&layout)?;
        chat_import::require_no_chat_import(&layout)?;
        cutover::require_no_rollback(&layout)?;
        let mut manifest = required(&layout)?;
        self.stop_inner(&layout, &mut manifest, force).await
    }

    pub async fn restart(&self, force: bool) -> ServiceResult<ServiceStatus> {
        let layout = ownership::paths(&self.spec, false)?;
        let _lock = ownership::lock(&layout)?;
        update::require_no_update(&layout)?;
        setup::require_no_setup(&layout)?;
        chat_import::require_no_chat_import(&layout)?;
        self.verify_cutover_start(&layout).await?;
        let mut manifest = required(&layout)?;
        self.stop_inner(&layout, &mut manifest, force).await?;
        self.start_inner(&layout, &mut manifest).await
    }

    /// Disable and unload only after the same lifecycle checks as ordinary stop.
    pub async fn disable(&self) -> ServiceResult<ServiceStatus> {
        self.stop(false).await
    }
    pub async fn unload(&self) -> ServiceResult<ServiceStatus> {
        self.stop(false).await
    }

    /// When a login launch is already verifying weights, wait for its
    /// socket before a second CLI competes for the same model lease.
    /// Do not hold a service lock or repeat any change while waiting.
    pub async fn wait_for_model_startup(&self) -> ServiceResult<()> {
        if self.spec.platform == ServicePlatform::Launchd {
            let mut verification = crate::paths::VerificationWait::default();
            verification.sample(&self.spec.paths, Duration::ZERO);
            if verification.active() {
                self.status_with_wait(verification).await?;
            }
        }
        Ok(())
    }

    pub async fn status(&self) -> ServiceResult<ServiceStatus> {
        self.status_with_wait(crate::paths::VerificationWait::default())
            .await
    }

    async fn status_with_wait(
        &self,
        mut verification: crate::paths::VerificationWait,
    ) -> ServiceResult<ServiceStatus> {
        // During a launchd handoff, the reported PID and state can briefly
        // disagree. Re-read ownership on every observation. Only retry this
        // read-only preflight, never a service mutation.
        let mut delays = [100, 250, 500].into_iter();
        let started = tokio::time::Instant::now();
        loop {
            let layout = ownership::paths(&self.spec, false)?;
            match self.status_once(&layout, started, &mut verification).await {
                Ok(Some(status)) => return Ok(status),
                Ok(None) => tokio::time::sleep(Duration::from_secs(1)).await,
                Err(ServiceError::ManagerTransition(detail))
                    if self.spec.platform == ServicePlatform::Launchd =>
                {
                    let Some(delay) = delays.next() else {
                        return Err(ServiceError::ManagerTransition(format!(
                            "{detail}. Check {:?} for startup errors.",
                            layout.stderr
                        )));
                    };
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    const DAEMON_UNAVAILABLE: &str =
        "manager reports a running service but its owned daemon is unavailable";

    fn waiting_for_socket(error: &ServiceError) -> bool {
        match error {
            ServiceError::ManagerTransition(_) => true,
            ServiceError::Degraded(message) => message == Self::DAEMON_UNAVAILABLE,
            _ => false,
        }
    }

    /// Only an enabled launchd job can be starting a verifier. Keep checking
    /// its registration and identity on each pass. Once hashing finishes,
    /// allow the usual startup time for the engine and socket to come up.
    async fn status_once(
        &self,
        layout: &Layout,
        started: tokio::time::Instant,
        verification: &mut crate::paths::VerificationWait,
    ) -> ServiceResult<Option<ServiceStatus>> {
        let mut status = match ownership::read(layout)? {
            Some(manifest) => match self.status_from(layout, &manifest).await {
                Err(error)
                    if self.spec.platform == ServicePlatform::Launchd
                        && manifest.current.enabled
                        && !manifest.current.inhibited
                        && Self::waiting_for_socket(&error)
                        && verification.extends(
                            &self.spec.paths,
                            started.elapsed(),
                            lifecycle::OPERATION_TIMEOUT,
                        ) =>
                {
                    return Ok(None);
                }
                result => result?,
            },
            None => empty_status(layout),
        };
        if status.pending.is_none()
            && let Some(update) = ownership::read_update(layout)?
        {
            status.pending = Some(update.activity().into());
        }
        if status.pending.is_none() && ownership::setup_pending(layout)? {
            status.pending = Some("setting_up".into());
        }
        if status.pending.is_none() && ownership::read_chat_import(layout)?.is_some() {
            status.pending = Some("importing_chats".into());
        }
        if status.pending.is_none() && cutover::is_rolling_back(layout)? {
            status.pending = Some("rolling_back_previous_setup".into());
        }
        Ok(Some(status))
    }

    /// Restore the prior owned registration, or remove a fresh installation.
    /// Session, configuration, and log data are never removed. Stop first.
    pub async fn rollback(&self) -> ServiceResult<ServiceStatus> {
        let layout = ownership::paths(&self.spec, false)?;
        let _lock = ownership::lock(&layout)?;
        update::require_no_update(&layout)?;
        setup::require_no_setup(&layout)?;
        chat_import::require_no_chat_import(&layout)?;
        cutover::require_no_rollback(&layout)?;
        let manifest = required(&layout)?;
        if manifest.drained_generation == Some(manifest.generation) {
            return Err(ServiceError::Degraded(
                "a drained migration requires forward recovery. Preserve the journal and verify a compatible replacement.".into(),
            ));
        }
        // The attempted installation may have stopped after saving its manifest
        // and before publishing its registration. Both recorded bytes are owned.
        let interrupted = matches!(
            manifest.pending.as_deref(),
            Some("installing" | "rolling_back")
        );
        if !interrupted {
            ownership::check_registration(&layout, &manifest)?;
        }
        let previous = manifest.previous.clone().map(|current| Manifest {
            current,
            previous: None,
            pending: None,
            shutdown_ticket: None,
            operation_before: None,
            ..manifest.clone()
        });
        recovery_registration(&layout, &manifest, previous.as_ref())?;
        if self.inspect_manager(&layout, Some(&manifest)).await?.state == ManagerState::Running
            || self.live(&layout, Some(&manifest)).await?.is_some()
        {
            return Err(ServiceError::Busy(
                "stop the daemon before rolling back its registration".into(),
            ));
        }
        let _offline = crate::StateGuard::acquire(&self.spec.paths)
            .map_err(|error| ServiceError::Busy(error.to_string()))?;
        // A new rollback to the desktop needs a graphical login. Finish an
        // interrupted conversion even without one so install can be retried.
        if !interrupted
            && manifest.current.background()
            && let Some(previous) = &previous
            && !previous.current.background()
        {
            self.inspect_manager(&layout, Some(previous))
                .await?
                .check_session(&previous.current)?;
        }
        self.restore_install(&layout, &manifest, previous.as_ref())
            .await?;
        match previous {
            Some(previous) => self.status_from(&layout, &previous).await,
            None => Ok(empty_status(&layout)),
        }
    }

    fn replacement_contents(
        &self,
        layout: &Layout,
        executable: &Path,
        current: &Registration,
    ) -> ServiceResult<String> {
        Self::render_for(self.spec.platform, layout, executable, current.background())
    }

    // A headless installation remains in the user domain after desktop
    // login. Desktop installations keep their original registration bytes.
    // Validate either form with a complete rendering, including on rollback.
    fn matches_registration(
        platform: ServicePlatform,
        layout: &Layout,
        registration: &Registration,
    ) -> ServiceResult<bool> {
        let expected = Self::render_for(
            platform,
            layout,
            &registration.executable,
            registration.background(),
        )?;
        Ok(expected == registration.contents)
    }

    fn render_for(
        platform: ServicePlatform,
        layout: &Layout,
        executable: &Path,
        background: bool,
    ) -> ServiceResult<String> {
        let spec = format::RenderSpec {
            name: layout.name,
            executable: executable.to_owned(),
            arguments: vec![
                "--state-dir".into(),
                layout.identity.state.clone().into_os_string(),
                "--config-dir".into(),
                layout.identity.config.clone().into_os_string(),
                "daemon".into(),
                "serve-managed".into(),
                "--service-id".into(),
                layout.identity.service_id.clone().into(),
            ],
            working_directory: layout.identity.home.clone(),
            stdout: layout.stdout.clone(),
            stderr: layout.stderr.clone(),
            environment: [
                ("HOME".into(), path_text(&layout.identity.home)?.into()),
                ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()),
            ]
            .into(),
            label: layout.identity.service_id.clone(),
        };
        match platform {
            ServicePlatform::Launchd => format::launchd_registration(&spec, background),
            ServicePlatform::Systemd => format::systemd(&spec),
        }
        .map_err(|error| ServiceError::Invalid(error.to_string()))
    }

    async fn status_from(
        &self,
        layout: &Layout,
        manifest: &Manifest,
    ) -> ServiceResult<ServiceStatus> {
        let executable = if matches!(
            manifest.pending.as_deref(),
            Some("installing" | "rolling_back")
        ) {
            match ownership::registration_file(
                layout,
                &manifest.current,
                manifest.previous.as_ref(),
            )? {
                RegistrationFile::Current => Some(manifest.current.executable.clone()),
                RegistrationFile::Previous => manifest
                    .previous
                    .as_ref()
                    .map(|prior| prior.executable.clone()),
                RegistrationFile::Missing => None,
            }
        } else {
            ownership::check_registration(layout, manifest)?;
            manifest
                .current
                .installed
                .then(|| manifest.current.executable.clone())
        };
        let manager = match self.inspect_manager(layout, Some(manifest)).await {
            // A failed candidate may be between attempts. Allow update's
            // read-only preflight to see that delay and resume rollback.
            Err(ServiceError::ManagerTransition(_))
                if self.spec.platform == ServicePlatform::Systemd
                    && matches!(
                        manifest.pending.as_deref(),
                        Some("starting" | "start_failed")
                    )
                    && ownership::read_update(layout)?
                        .is_some_and(|update| update.keeps_boot_enabled()) =>
            {
                self.failed_activation_view(layout, manifest).await?
            }
            result => result?,
        };
        // Setup and update use this snapshot before recording a transaction.
        // A missing desktop job cannot use the user domain's enabled state.
        manager.check_session(&manifest.current)?;
        let daemon = self
            .live(layout, Some(manifest))
            .await?
            .map(|status| status.identity);
        if let Some(identity) = &daemon {
            require_manager_pid(&manager, identity)?;
        }
        if manager.state == ManagerState::Running && daemon.is_none() {
            return Err(ServiceError::Degraded(Self::DAEMON_UNAVAILABLE.into()));
        }
        Ok(Self::observed_status(
            layout, manifest, manager, executable, daemon,
        ))
    }

    fn observed_status(
        layout: &Layout,
        manifest: &Manifest,
        manager: manager::ManagerView,
        executable: Option<PathBuf>,
        daemon: Option<DaemonIdentity>,
    ) -> ServiceStatus {
        ServiceStatus {
            service_id: layout.identity.service_id.clone(),
            platform: layout.identity.platform,
            registration: layout.identity.registration.clone(),
            installed: executable.is_some(),
            executable,
            previous_executable: manifest
                .previous
                .as_ref()
                .map(|prior| prior.executable.clone()),
            enabled: manager.enabled.unwrap_or(manifest.current.enabled),
            inhibited: manifest.current.inhibited,
            manager_state: manager.state,
            generation: manifest.generation,
            pending: manifest.pending.clone(),
            daemon,
        }
    }

    async fn live(
        &self,
        layout: &Layout,
        manifest: Option<&Manifest>,
    ) -> ServiceResult<Option<LifecycleStatus>> {
        let Some(control) = &self.lifecycle else {
            return Ok(None);
        };
        let Some(status) = control.inspect().await? else {
            return Ok(None);
        };
        let expected_executable = manifest.map_or(&self.spec.executable, |manifest| {
            &manifest.current.executable
        });
        let identity = &status.identity;
        if identity.service_id.as_deref() != Some(&layout.identity.service_id)
            || identity.state_dir != layout.identity.state
            || identity.config_dir != layout.identity.config
            || identity.executable != *expected_executable
        {
            return Err(ServiceError::Ownership(
                "live daemon identity differs from the owned service".into(),
            ));
        }
        Ok(Some(status))
    }

    // A previous executable may predate the daemon's own missing-journal
    // check. Refuse before enabling or starting it, including on retries.
    fn check_journal_start(&self) -> ServiceResult<()> {
        crate::environment_purge::check_journal_start(&self.spec.paths)
            .map_err(|error| ServiceError::Degraded(error.to_string()))
    }

    async fn restore_install(
        &self,
        layout: &Layout,
        attempted: &Manifest,
        previous: Option<&Manifest>,
    ) -> ServiceResult<()> {
        let file = recovery_registration(layout, attempted, previous)?;
        if previous.is_some_and(|owner| owner.current.enabled) {
            self.check_journal_start()?;
        }
        let mut rollback = attempted.clone();
        rollback.current.enabled = false;
        rollback.current.inhibited = true;
        rollback.pending = Some("rolling_back".into());
        let manager = self.inspect_manager(layout, Some(&rollback)).await?;
        manager.check_session(&rollback.current)?;
        if manager.state == ManagerState::Running {
            return Err(ServiceError::Busy(
                "cannot restore registration while a daemon is running".into(),
            ));
        }
        ownership::save(layout, &rollback)?;
        // A first installation interrupted before publication has no unit to
        // disable. Some systemd versions return an error for a missing file.
        if file != RegistrationFile::Missing || manager.state != ManagerState::Unloaded {
            self.disable_manager(layout).await?;
            self.unload_manager(layout, &rollback).await?;
        }
        if let Some(previous) = previous {
            recovery_registration(layout, &rollback, Some(previous))?;
            ownership::activate_file(layout, &previous.current, false)?;
            self.reload_manager(layout).await?;
            // Converting an unloaded desktop registration over SSH only
            // changes enablement in the user domain. A failed install must
            // be able to put the original plist back without a desktop.
            if previous.current.enabled
                && (previous.current.background() == attempted.current.background()
                    || !self
                        .inspect_manager(layout, Some(previous))
                        .await?
                        .background())
            {
                self.enable_manager(layout, previous).await?;
            }
            ownership::save(layout, previous)?;
        } else {
            ownership::remove_registration(layout, &rollback)?;
            self.reload_manager(layout).await?;
            ownership::remove_manifest(layout)?;
        }
        Ok(())
    }
}

fn require_manager_pid(
    manager: &manager::ManagerView,
    identity: &DaemonIdentity,
) -> ServiceResult<()> {
    if manager.state == ManagerState::Running && manager.pid == Some(identity.pid) {
        return Ok(());
    }
    Err(ServiceError::Ownership(
        "daemon process differs from the service manager's process".into(),
    ))
}

pub fn verify_managed_start(
    paths: &RuntimePaths,
    service_id: &str,
    current_exe: &Path,
) -> ServiceResult<bool> {
    let candidate = ownership::candidate(paths)?;
    let spec = ServiceSpec {
        platform: candidate.identity.platform,
        executable: current_exe.to_owned(),
        home: candidate.identity.home.clone(),
        paths: paths.clone(),
        uid: rustix::process::geteuid().as_raw(),
    };
    let layout = ownership::paths(&spec, false)?;
    let manifest = required(&layout)?;
    ownership::check_registration(&layout, &manifest)?;
    if service_id != manifest.identity.service_id
        || ownership::executable(current_exe)? != manifest.current.executable
    {
        return Err(ServiceError::Ownership(
            "managed startup identity differs from registration".into(),
        ));
    }
    Ok(manifest.current.installed
        && manifest.current.enabled
        && !manifest.current.inhibited
        && !cutover::is_rolling_back(&layout)?
        && matches!(manifest.pending.as_deref(), None | Some("starting"))
        && !(manifest.identity.platform == ServicePlatform::Systemd
            && update::handover::hold_managed_start(paths, &manifest)?))
}

fn recovery_registration(
    layout: &Layout,
    attempted: &Manifest,
    previous: Option<&Manifest>,
) -> ServiceResult<RegistrationFile> {
    let file = ownership::registration_file(
        layout,
        &attempted.current,
        previous.map(|manifest| &manifest.current),
    )?;
    if file == RegistrationFile::Missing && previous.is_some() {
        return Err(ServiceError::Ownership(
            "both owned service registrations are missing".into(),
        ));
    }
    Ok(file)
}

impl Registration {
    fn background(&self) -> bool {
        self.contents.contains(BACKGROUND)
    }
}

fn required(layout: &Layout) -> ServiceResult<Manifest> {
    ownership::read(layout)?.ok_or_else(|| {
        ServiceError::Ownership("this state directory has no owned service installation".into())
    })
}

fn empty_status(layout: &Layout) -> ServiceStatus {
    ServiceStatus {
        service_id: layout.identity.service_id.clone(),
        platform: layout.identity.platform,
        registration: layout.identity.registration.clone(),
        installed: false,
        executable: None,
        previous_executable: None,
        enabled: false,
        inhibited: true,
        manager_state: ManagerState::Unloaded,
        generation: 0,
        pending: None,
        daemon: None,
    }
}

fn path_text(path: &Path) -> ServiceResult<&str> {
    path.to_str()
        .ok_or_else(|| ServiceError::Invalid("service paths must be UTF-8".into()))
}
