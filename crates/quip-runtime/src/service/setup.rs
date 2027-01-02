//! Apply a prepared settings snapshot together with the owned service.

use super::legacy::{LegacySnapshot, PORT};
use super::*;
use crate::engine::linux_provision::StagedUpgrade;
use crate::settings::{
    ExecutionSettings, Settings, SettingsActivation, SettingsError, SettingsStamp, SettingsStore,
    SetupSettings,
};

#[cfg(test)]
mod tests;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PendingSetup {
    version: u32,
    before: Option<Manifest>,
    daemon_before: Option<DaemonIdentity>,
    executable: PathBuf,
    settings: SetupSettings,
    restoring: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy: Option<LegacySnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    linux_upgrade: Option<StagedUpgrade>,
}

pub(super) fn require_no_setup(layout: &Layout) -> ServiceResult<()> {
    if ownership::setup_pending(layout)? {
        return Err(ServiceError::Degraded(
            "rerun quip setup to recover a pending activation".into(),
        ));
    }
    Ok(())
}

async fn setup_step(layout: &Layout, point: &str, step: &str) -> ServiceResult<()> {
    if let Some(error) =
        quip_types::fault::io_async(point, Some(step), Some(&layout.identity.state)).await
    {
        return Err(error.into());
    }
    Ok(())
}

impl ServiceManager {
    /// Recover an interrupted setup before selecting a new settings snapshot.
    pub async fn recover_setup(&self) -> ServiceResult<()> {
        let layout = ownership::paths(&self.spec, true)?;
        let _operation = ownership::lock(&layout)?;
        update::require_no_update(&layout)?;
        chat_import::require_no_chat_import(&layout)?;
        cutover::require_no_rollback(&layout)?;
        let Some(mut pending) = ownership::read_setup(&layout)? else {
            return Ok(());
        };
        let store = SettingsStore::open(&layout.identity.config).map_err(settings_error)?;
        let settings = store.lock_activation().map_err(settings_error)?;
        self.recover_setup_inner(&layout, &store, &settings, &mut pending)
            .await
    }

    /// Switch the owned daemon and settings once the caller has staged and
    /// verified the entire backend. This never forces an active turn to stop.
    pub async fn activate_setup(
        &self,
        expected: Option<&SettingsStamp>,
        desired: Settings,
    ) -> ServiceResult<ServiceStatus> {
        self.activate_prepared(expected, desired, None, None, None)
            .await
            .map(|(status, _)| status)
    }

    /// Request boot-time startup on first setup, after the service is ready
    /// and the activation transaction has released its locks.
    pub async fn activate_setup_with_linger(
        &self,
        expected: Option<&SettingsStamp>,
        desired: Settings,
    ) -> ServiceResult<(ServiceStatus, Option<Linger>)> {
        let (status, first_install) = self
            .activate_prepared(expected, desired, None, None, None)
            .await?;
        Ok((status, self.install_linger(first_install).await))
    }

    /// Apply a verified edit to the daemon the client observed, using the same
    /// drain and rollback transaction as setup. Setup itself may install a new
    /// service or executable.
    pub async fn activate_settings(
        &self,
        expected: &SettingsStamp,
        desired: Settings,
        daemon: &DaemonIdentity,
    ) -> ServiceResult<ServiceStatus> {
        self.activate_prepared(Some(expected), desired, Some(daemon), None, None)
            .await
            .map(|(status, _)| status)
    }

    /// Replace the pinned CUDA server while keeping the exact saved
    /// document. Only the new daemon can have read the staged receipt.
    pub async fn activate_linux_upgrade(
        &self,
        current: &crate::SettingsSnapshot,
        daemon: &DaemonIdentity,
        upgrade: StagedUpgrade,
    ) -> ServiceResult<ServiceStatus> {
        if !matches!(
            current.settings.execution,
            ExecutionSettings::ManagedLlamaCpp(_)
        ) {
            return Err(ServiceError::Invalid("expected managed llama.cpp".into()));
        }
        self.activate_prepared(
            Some(&current.stamp),
            current.settings.clone(),
            Some(daemon),
            None,
            Some(upgrade),
        )
        .await
        .map(|(status, _)| status)
    }

    /// Activate managed oMLX on the legacy port after parking the verified
    /// launch agent of the earlier install and recording its original state.
    pub async fn activate_setup_cutover(
        &self,
        expected: Option<&SettingsStamp>,
        mut desired: Settings,
        source_runtime: &Path,
    ) -> ServiceResult<ServiceStatus> {
        let ExecutionSettings::ManagedOmlx(managed) = &mut desired.execution else {
            return Err(ServiceError::Invalid(
                "taking over your previous setup requires a managed oMLX setup".into(),
            ));
        };
        managed.port = Some(PORT);
        self.activate_prepared(expected, desired, None, Some(source_runtime), None)
            .await
            .map(|(status, _)| status)
    }

    async fn activate_prepared(
        &self,
        expected: Option<&SettingsStamp>,
        mut desired: Settings,
        expected_daemon: Option<&DaemonIdentity>,
        source_runtime: Option<&Path>,
        linux_upgrade: Option<StagedUpgrade>,
    ) -> ServiceResult<(ServiceStatus, bool)> {
        desired.validate().map_err(settings_error)?;
        let layout = ownership::paths(&self.spec, true)?;
        let _operation = ownership::lock(&layout)?;
        update::require_no_update(&layout)?;
        require_no_setup(&layout)?;
        chat_import::require_no_chat_import(&layout)?;
        let already_active = self.check_active_cutover(&layout, source_runtime).await?;
        if already_active {
            let ExecutionSettings::ManagedOmlx(managed) = &mut desired.execution else {
                return Err(ServiceError::Invalid(
                    "the current takeover of your previous setup requires managed oMLX".into(),
                ));
            };
            managed.port = Some(PORT);
        } else if source_runtime.is_none()
            && let ExecutionSettings::ManagedOmlx(managed) = &mut desired.execution
            && managed.port == Some(PORT)
            && cutover::was_rolled_back(&layout)?
        {
            managed.port = None;
        }
        let store = SettingsStore::open(&layout.identity.config).map_err(settings_error)?;
        let settings = store.lock_activation().map_err(settings_error)?;
        let prepared = settings
            .prepare(expected, desired)
            .map_err(settings_error)?;
        if let Some(upgrade) = &linux_upgrade {
            if !settings.applied(&prepared).map_err(settings_error)? {
                return Err(settings_error(SettingsError::Conflict));
            }
            upgrade
                .check(&layout.identity.state)
                .map_err(upgrade_error)?;
        }
        let before = ownership::read(&layout)?;
        let baseline = if let Some(manifest) = &before {
            if manifest.pending.is_some() {
                return Err(ServiceError::Degraded(
                    "finish the pending daemon operation before setup".into(),
                ));
            }
            self.status_from(&layout, manifest).await?
        } else {
            empty_status(&layout)
        };
        if let Some(daemon) = expected_daemon
            && (baseline.daemon.as_ref() != Some(daemon)
                || self.spec.executable != daemon.executable)
        {
            return Err(ServiceError::Ownership(
                "the daemon changed before settings activation. Retry with the current daemon"
                    .into(),
            ));
        }
        let (legacy, _source_lock) = match source_runtime {
            Some(source) if !already_active => {
                let (snapshot, lock) = self.snapshot_legacy(&layout, source).await?;
                (Some(snapshot), Some(lock))
            }
            _ => (None, None),
        };
        let executable = ownership::stage_executable(&layout, &self.spec.executable)?;
        let mut pending = PendingSetup {
            version: 1,
            before,
            daemon_before: baseline.daemon.clone(),
            executable,
            settings: prepared,
            restoring: false,
            legacy,
            linux_upgrade,
        };
        if pending.legacy.is_none()
            && target_is_ready(&layout, &baseline, &store, &settings, &pending)?
        {
            return Ok((baseline, false));
        }
        ownership::save_setup(&layout, &pending)?;
        let result = async {
            setup_step(&layout, "setup.activate", "saved").await?;
            if let Some(mut manifest) = ownership::read(&layout)? {
                self.stop_with_transition_wait(&layout, &mut manifest)
                    .await?;
            }
            setup_step(&layout, "setup.activate", "stopped").await?;
            if let Some(legacy) = &pending.legacy {
                self.park_legacy(&layout, legacy).await?;
                setup_step(&layout, "setup.activate", "legacy_parked").await?;
            }
            settings.apply(&pending.settings).map_err(settings_error)?;
            if let Some(upgrade) = &pending.linux_upgrade {
                upgrade
                    .publish(&layout.identity.state)
                    .map_err(upgrade_error)?;
            }
            setup_step(&layout, "setup.activate", "settings_applied").await?;
            self.install_inner(&layout).await?;
            setup_step(&layout, "setup.activate", "installed").await?;
            let mut manifest = required(&layout)?;
            let started = self.start_inner(&layout, &mut manifest).await?;
            setup_step(&layout, "setup.activate", "started").await?;
            if !target_is_ready(&layout, &started, &store, &settings, &pending)? {
                return Err(ServiceError::Lifecycle(
                    "daemon did not apply the prepared settings snapshot".into(),
                ));
            }
            setup_step(&layout, "setup.activate", "ready").await?;
            if let Some(legacy) = &pending.legacy {
                self.commit_cutover(&layout, legacy).await?;
                setup_step(&layout, "setup.activate", "cutover_committed").await?;
            }
            Ok(started)
        }
        .await;

        match result {
            Ok(started) => {
                ownership::remove_setup(&layout)?;
                Ok((started, pending.before.is_none()))
            }
            Err(error) => match self.restore_setup(&layout, &settings, &mut pending).await {
                Ok(()) if expected_daemon.is_some() && !matches!(error, ServiceError::Busy(_)) => {
                    Err(ServiceError::SettingsRestored(error.to_string()))
                }
                Ok(()) => Err(error),
                Err(recovery) => Err(ServiceError::Degraded(format!(
                    "setup failed ({error}); rerun setup to continue recovery ({recovery})"
                ))),
            },
        }
    }

    async fn recover_setup_inner(
        &self,
        layout: &Layout,
        store: &SettingsStore,
        settings: &SettingsActivation,
        pending: &mut PendingSetup,
    ) -> ServiceResult<()> {
        let manifest = ownership::read(layout)?;
        pending.validate(self, layout, manifest.as_ref())?;
        let _source_lock = pending
            .legacy
            .as_ref()
            .map(|legacy| legacy.lock(layout))
            .transpose()?;
        // A crash after restarting the predecessor leaves the setup record
        // behind. Its new instance ID differs from daemon_before. Require the
        // restored registration, document and live daemon to agree before
        // finishing without another drain and restart.
        if pending.restoring
            && !pending.upgrade_active(layout)?
            && pending.daemon_before.is_some()
            && let Some(prior) = &manifest
            && pending.before.as_ref() == Some(prior)
            && prior.pending.is_none()
            && !prior.current.inhibited
            && let Some(stamp) = settings
                .restored_stamp(&pending.settings)
                .map_err(settings_error)?
            && let Some(live) = self.live(layout, Some(prior)).await?
            && live.admission_open
            && daemon_applied(layout, store, &live.identity, &stamp)?
        {
            ownership::check_registration(layout, prior)?;
            let manager = self.inspect_manager(layout, Some(prior)).await?;
            require_manager_pid(&manager, &live.identity)?;
            let legacy_restored = match &pending.legacy {
                None => true,
                Some(legacy) => {
                    (ownership::read_cutover(layout)?.is_none()
                        || cutover::was_rolled_back(layout)?)
                        && self.verify_legacy_restore(layout, legacy).await.is_ok()
                }
            };
            if manager.enabled.unwrap_or(prior.current.enabled) && legacy_restored {
                return ownership::remove_setup(layout);
            }
        }
        if !pending.restoring
            && let Some(manifest) = &manifest
            && manifest.pending.is_none()
            && let Ok(status) = self.status_from(layout, manifest).await
            && target_is_ready(layout, &status, store, settings, pending)?
        {
            if let Some(legacy) = &pending.legacy {
                self.commit_cutover(layout, legacy).await?;
            }
            return ownership::remove_setup(layout);
        }
        self.restore_setup(layout, settings, pending).await
    }

    async fn restore_setup(
        &self,
        layout: &Layout,
        settings: &SettingsActivation,
        pending: &mut PendingSetup,
    ) -> ServiceResult<()> {
        let mut manifest = ownership::read(layout)?;
        pending.validate(self, layout, manifest.as_ref())?;
        settings
            .verify_recoverable(&pending.settings)
            .map_err(settings_error)?;
        pending.restoring = true;
        ownership::save_setup(layout, pending)?;
        setup_step(layout, "setup.restore", "marked").await?;

        // A refused ordinary stop leaves admission and the original process
        // intact. Do not stop that process a second time as part of rollback.
        if let (Some(before), Some(current)) = (&pending.daemon_before, &manifest)
            && current.pending.is_none()
            && !pending.upgrade_active(layout)?
            && self
                .live(layout, Some(current))
                .await?
                .is_some_and(|live| live.identity == *before && live.admission_open)
        {
            settings
                .restore(&pending.settings)
                .map_err(settings_error)?;
            return ownership::remove_setup(layout);
        }

        if let Some(current) = &mut manifest
            && !matches!(
                current.pending.as_deref(),
                Some("installing" | "rolling_back")
            )
        {
            self.stop_with_transition_wait(layout, current).await?;
        }
        setup_step(layout, "setup.restore", "stopped").await?;
        if let Some(upgrade) = &pending.linux_upgrade {
            upgrade
                .withdraw(&layout.identity.state)
                .map_err(upgrade_error)?;
        }
        settings
            .restore(&pending.settings)
            .map_err(settings_error)?;
        setup_step(layout, "setup.restore", "settings_restored").await?;
        if let Some(legacy) = &pending.legacy {
            self.restore_setup_legacy(layout, legacy).await?;
            setup_step(layout, "setup.restore", "legacy_restored").await?;
        }
        if let Some(current) = &manifest {
            self.restore_install(layout, current, pending.before.as_ref())
                .await?;
        }
        setup_step(layout, "setup.restore", "install_restored").await?;
        if pending.daemon_before.is_some() {
            let mut before = required(layout)?;
            self.start_inner(layout, &mut before).await?;
            setup_step(layout, "setup.restore", "started").await?;
        }
        ownership::remove_setup(layout)
    }

    pub(super) async fn stop_with_transition_wait(
        &self,
        layout: &Layout,
        manifest: &mut Manifest,
    ) -> ServiceResult<()> {
        // Inhibiting a failed worker can leave launchd finishing a scheduled
        // exit. Let that owned transition settle before trying to unload.
        let until = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            match self.stop_inner(layout, manifest, false).await {
                Err(ServiceError::ManagerTransition(_)) if tokio::time::Instant::now() < until => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                result => return result.map(|_| ()),
            }
        }
    }
}

impl PendingSetup {
    fn upgrade_active(&self, layout: &Layout) -> ServiceResult<bool> {
        self.linux_upgrade.as_ref().map_or(Ok(false), |upgrade| {
            upgrade
                .active(&layout.identity.state)
                .map_err(upgrade_error)
        })
    }

    fn validate(
        &self,
        manager: &ServiceManager,
        layout: &Layout,
        current: Option<&Manifest>,
    ) -> ServiceResult<()> {
        if self.version != 1 || (self.before.is_some() && current.is_none()) {
            return Err(ServiceError::Ownership(
                "setup record differs from the owned service".into(),
            ));
        }
        if let Some(before) = &self.before {
            ownership::validate(layout, before)?;
        }
        let digest = self
            .executable
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .ok_or_else(|| ServiceError::Ownership("setup executable digest is invalid".into()))?;
        if ownership::verify_staged_executable(layout, digest)? != self.executable {
            return Err(ServiceError::Ownership(
                "setup executable is outside the owned generation".into(),
            ));
        }
        if let Some(current) = current {
            let same_original = self.before.as_ref().is_some_and(|before| {
                before.generation == current.generation
                    && before.current.digest == current.current.digest
            });
            let candidate_generation = self
                .before
                .as_ref()
                .map_or(Some(1), |before| before.generation.checked_add(1));
            let same_target = candidate_generation == Some(current.generation)
                && current.current.executable == self.executable
                && ServiceManager::matches_registration(
                    manager.spec.platform,
                    layout,
                    &current.current,
                )?;
            if !same_original && !same_target {
                return Err(ServiceError::Ownership(
                    "service changed since setup was staged".into(),
                ));
            }
        }
        Ok(())
    }
}

fn target_is_ready(
    layout: &Layout,
    service: &ServiceStatus,
    store: &SettingsStore,
    settings: &SettingsActivation,
    pending: &PendingSetup,
) -> ServiceResult<bool> {
    let Some(daemon) = &service.daemon else {
        return Ok(false);
    };
    if let Some(upgrade) = &pending.linux_upgrade
        && (pending
            .daemon_before
            .as_ref()
            .is_none_or(|old| old.instance_id == daemon.instance_id)
            || !upgrade
                .ready(&layout.identity.state)
                .map_err(upgrade_error)?)
    {
        return Ok(false);
    }
    if service.executable.as_ref() != Some(&pending.executable)
        || service.inhibited
        || !settings
            .applied(&pending.settings)
            .map_err(settings_error)?
    {
        return Ok(false);
    }
    let stamp = settings
        .desired_stamp(&pending.settings)
        .map_err(settings_error)?;
    daemon_applied(layout, store, daemon, &stamp)
}

fn daemon_applied(
    layout: &Layout,
    store: &SettingsStore,
    daemon: &DaemonIdentity,
    stamp: &SettingsStamp,
) -> ServiceResult<bool> {
    Ok(store
        .load_applied(&layout.identity.state)
        .map_err(settings_error)?
        .is_some_and(|record| {
            record.daemon == *daemon
                && record.captured.as_ref() == Some(stamp)
                && !record.has_overrides
        }))
}

pub(super) fn settings_error(error: SettingsError) -> ServiceError {
    match error {
        SettingsError::Io(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            ServiceError::Busy("another operation holds the settings lock".into())
        }
        error => ServiceError::Invalid(error.to_string()),
    }
}

fn upgrade_error(error: crate::engine::linux_provision::ProvisionError) -> ServiceError {
    ServiceError::Invalid(format!("CUDA upgrade receipt check failed: {error}"))
}
