//! Replace an owned service binary under the same lock as lifecycle commands.

use super::*;

pub(super) mod handover;
mod recovery;

#[cfg(test)]
pub(super) mod tests;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Applying,
    Restoring,
    Drain(Box<handover::Drain>),
}

/// Keep the original manager policy and exact registrations until readiness
/// succeeds. The manifest separately records individual stop and start steps.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "UpdateRecord", into = "UpdateRecord")]
pub(super) struct PendingUpdate {
    version: u32,
    before: Manifest,
    candidate: Registration,
    restart: bool,
    phase: Phase,
    /// Keep the boot ID through the last owner write, until the update
    /// transaction itself is retired. A reboot can interrupt either write.
    boot: Option<UpdateBoot>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBoot {
    boot_id: String,
    approval: Option<CommandId>,
}

// Older daemons also read update.json during activation and rollback.
// They reject extra transaction fields, but accept registration metadata.
// Keep that metadata out of the installed registration itself.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateRecord {
    version: u32,
    before: Manifest,
    candidate: CandidateRecord,
    restart: bool,
    phase: Phase,
}

#[derive(Serialize, Deserialize)]
struct CandidateRecord {
    #[serde(flatten)]
    registration: Registration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot: Option<UpdateBoot>,
}

impl From<PendingUpdate> for UpdateRecord {
    fn from(update: PendingUpdate) -> Self {
        Self {
            version: update.version,
            before: update.before,
            candidate: CandidateRecord {
                registration: update.candidate,
                boot: update.boot,
            },
            restart: update.restart,
            phase: update.phase,
        }
    }
}

impl From<UpdateRecord> for PendingUpdate {
    fn from(record: UpdateRecord) -> Self {
        Self {
            version: record.version,
            before: record.before,
            candidate: record.candidate.registration,
            boot: record.candidate.boot,
            restart: record.restart,
            phase: record.phase,
        }
    }
}

impl PendingUpdate {
    pub(super) fn keeps_boot_enabled(&self) -> bool {
        self.boot.is_some()
    }

    pub(super) fn activity(&self) -> &'static str {
        match &self.phase {
            Phase::Drain(drain) => drain.activity(),
            _ => "updating",
        }
    }

    fn destination(&self) -> ServiceResult<u64> {
        self.before
            .generation
            .checked_add(1)
            .ok_or_else(|| ServiceError::Invalid("service generation exhausted".into()))
    }

    fn validate(&self, manager: &ServiceManager, layout: &Layout) -> ServiceResult<()> {
        ownership::validate(layout, &self.before)?;
        let executable = &self.candidate.executable;
        let digest = generation_digest(executable).ok_or_else(|| {
            ServiceError::Ownership("pending service update lacks an executable digest".into())
        })?;
        if self.version != 1
            || self.before.pending.is_some()
            || self.boot.as_ref().is_some_and(|boot| {
                !self.restart
                    || manager.spec.platform != ServicePlatform::Systemd
                    || boot.boot_id.is_empty()
            })
            || self.before.shutdown_ticket.is_some()
            || self.before.operation_before.is_some()
            || !self.before.current.installed
            || (self.restart && (!self.before.current.enabled || self.before.current.inhibited))
            || !self.candidate.installed
            || self.candidate.enabled != matches!(self.phase, Phase::Drain(_))
            || !self.candidate.inhibited
            || *executable != layout.generation_executable(digest)
            || self.candidate.contents
                != manager.replacement_contents(layout, executable, &self.before.current)?
            || self.candidate.digest != ownership::hash(self.candidate.contents.as_bytes())
            || same_registration(&self.before.current, &self.candidate)
        {
            return Err(ServiceError::Ownership(
                "pending service update differs from the owned installation".into(),
            ));
        }
        self.destination()?;
        Ok(())
    }

    fn is_original(&self, manifest: &Manifest) -> bool {
        manifest.generation == self.before.generation
            && same_registration(&manifest.current, &self.before.current)
    }

    fn is_candidate(&self, manifest: &Manifest) -> ServiceResult<bool> {
        Ok(manifest.generation == self.destination()?
            && (!matches!(self.phase, Phase::Drain(_))
                || manifest.drained_generation == Some(manifest.generation))
            && same_registration(&manifest.current, &self.candidate)
            && manifest.previous.as_ref() == Some(&self.before.current))
    }
}

fn same_registration(left: &Registration, right: &Registration) -> bool {
    left.executable == right.executable
        && left.contents == right.contents
        && left.digest == right.digest
        && left.installed == right.installed
}

fn generation_digest(path: &Path) -> Option<&str> {
    let digest = path.parent()?.file_name()?.to_str()?;
    (digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then_some(digest)
}

/// Resolve an installed terminal update at idle or after a protocol refusal.
/// Pass the local installation's paths even for a remote chat, and the
/// absolute path of the running generation captured before the update.
/// This reads private installation records and hashes binaries. Run it
/// outside the event loop. It never consults a socket or a service manager.
pub fn updated_client(paths: &RuntimePaths, running: &Path) -> ServiceResult<Option<PathBuf>> {
    let Some(home) = std::env::var_os("HOME") else {
        return Ok(None);
    };
    updated_client_for(&ServiceSpec {
        platform: ServicePlatform::current(),
        executable: running.into(),
        paths: paths.clone(),
        uid: rustix::process::geteuid().as_raw(),
        home: home.into(),
    })
}

fn updated_client_for(spec: &ServiceSpec) -> ServiceResult<Option<PathBuf>> {
    if spec.paths.is_remote()
        || !spec.paths.config.is_absolute()
        || !spec.paths.state.is_absolute()
        || !spec.home.is_absolute()
        || !spec.executable.is_absolute()
        || generation_digest(&spec.executable).is_none()
    {
        return Ok(None);
    }
    match replacement(spec) {
        Err(ServiceError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        result => result,
    }
}

pub(super) fn settled_owner(layout: &Layout) -> ServiceResult<Option<Manifest>> {
    ownership::owned_directory(&layout.directory, true)?;
    let Some(owner) = ownership::read(layout)? else {
        return Ok(None);
    };
    if owner.generation == 0
        || !owner.current.installed
        || owner.pending.is_some()
        || owner.shutdown_ticket.is_some()
        || owner.operation_before.is_some()
        || ownership::read_update(layout)?.is_some()
        || ownership::setup_pending(layout)?
        || cutover::is_rolling_back(layout)?
    {
        return Ok(None);
    }
    ownership::check_registration(layout, &owner)?;
    Ok(Some(owner))
}

pub(super) fn staged_digest<'a>(layout: &Layout, path: &'a Path) -> Option<&'a str> {
    generation_digest(path).filter(|digest| layout.generation_executable(digest) == path)
}

impl ServiceSpec {
    /// A terminal may relinquish a never-saved chat only when it belongs
    /// to this installation. A standalone binary can share the daemon
    /// socket without being eligible for a client upgrade.
    pub fn registered_client(&self) -> ServiceResult<bool> {
        if self.paths.is_remote() || generation_digest(&self.executable).is_none() {
            return Ok(false);
        }
        let layout = ownership::paths(self, false)?;
        if staged_digest(&layout, &self.executable).is_none() {
            return Ok(false);
        }
        let Some(owner) = settled_owner(&layout)? else {
            return Ok(false);
        };
        Ok(owner.current.executable == self.executable
            && ServiceManager::matches_registration(self.platform, &layout, &owner.current)?)
    }

    /// Bind a regular launcher to the current service generation before
    /// its first update replaces the launcher with a symlink. Only the
    /// private, verified copy may serve as the source of a later handoff.
    pub fn registered_launcher(&self) -> ServiceResult<Option<PathBuf>> {
        if self.paths.is_remote() || !self.executable.is_absolute() {
            return Ok(None);
        }
        let layout = ownership::paths(self, false)?;
        let Some(owner) = settled_owner(&layout)? else {
            return Ok(None);
        };
        let current = &owner.current.executable;
        let Some(digest) = staged_digest(&layout, current) else {
            return Ok(None);
        };
        if !ServiceManager::matches_registration(self.platform, &layout, &owner.current)? {
            return Ok(None);
        }
        ownership::verify_launcher(&self.executable, digest)?;
        let verified = ownership::verify_staged_executable(&layout, digest)?;
        Ok((settled_owner(&layout)?.as_ref() == Some(&owner)).then_some(verified))
    }
}

fn replacement(spec: &ServiceSpec) -> ServiceResult<Option<PathBuf>> {
    let layout = ownership::paths(spec, false)?;
    let running = &spec.executable;
    let Some(source) = staged_digest(&layout, running) else {
        return Ok(None);
    };
    let Some(owner) = settled_owner(&layout)? else {
        return Ok(None);
    };
    let Some(previous) = &owner.previous else {
        return Ok(None);
    };
    let target = &owner.current.executable;
    let Some(digest) = staged_digest(&layout, target) else {
        return Ok(None);
    };
    let Some(prior) = staged_digest(&layout, &previous.executable) else {
        return Ok(None);
    };
    if owner.generation < 2
        || target == running
        || target == &previous.executable
        || !previous.installed
        || !ServiceManager::matches_registration(spec.platform, &layout, &owner.current)?
        || !ServiceManager::matches_registration(spec.platform, &layout, previous)?
    {
        return Ok(None);
    }

    // Only verified binaries in the same private store can participate.
    // The manifest names one predecessor. For a terminal that slept through
    // several updates, additionally refuse ambiguous ordering or a candidate
    // staged more recently than either registered generation.
    ownership::verify_staged_executable(&layout, source)?;
    if source != prior {
        if owner.generation < 3 {
            return Ok(None);
        }
        ownership::verify_staged_executable(&layout, prior)?;
    }
    let executable = ownership::verify_staged_executable(&layout, digest)?;
    if source != prior {
        let staged = running.symlink_metadata()?.modified()?;
        if staged >= previous.executable.symlink_metadata()?.modified()?
            || staged >= executable.symlink_metadata()?.modified()?
        {
            return Ok(None);
        }
    }
    // An update or rollback may have won while both files were hashed.
    if settled_owner(&layout)?.as_ref() != Some(&owner) {
        return Ok(None);
    }
    Ok(Some(executable))
}

pub(super) fn require_no_update(layout: &Layout) -> ServiceResult<()> {
    if let Some(update) = ownership::read_update(layout)? {
        if matches!(update.phase, Phase::Drain(_)) {
            return Err(ServiceError::Degraded(
                "finish the explicit drained update with its original approval and proof before changing the service".into(),
            ));
        }
        return Err(ServiceError::Degraded(
            "retry the pending service update before changing registration or lifecycle".into(),
        ));
    }
    require_no_reservation(layout)
}

// The immutable approval is reserved just before the service marker is
// saved. An interrupted installer can leave only the reservation behind.
fn require_no_reservation(layout: &Layout) -> ServiceResult<()> {
    let id = &layout.identity;
    if id.platform == ServicePlatform::Systemd
        && handover::rollback_reserved(&RuntimePaths::new(&id.state, &id.config)?)?
    {
        return Err(ServiceError::Degraded(
            "resume or cancel the reserved drain before changing the service".into(),
        ));
    }
    Ok(())
}

/// A retry must keep the original approval ID, executable and launcher
/// until the service marker is gone. Only staging the recorded executable
/// on launchd is allowed. Writing an approval is a separate operation.
fn check_ordinary_queue_write(config: &Path, staging: Option<&str>) -> ServiceResult<()> {
    let Some(update) = ownership::read_update_in(&config.join("service"))? else {
        return Ok(());
    };
    let reason = if matches!(update.phase, Phase::Drain(_)) {
        "finish the explicit drained update first"
    } else if update.before.identity.platform == ServicePlatform::Launchd
        && staging
            .is_some_and(|digest| generation_digest(&update.candidate.executable) == Some(digest))
    {
        return Ok(());
    } else {
        "an update is already in progress. Retry a queued update with `quip update --wait` without `--from-binary`. For a package update, retry from the original installed command."
    };
    Err(ServiceError::Degraded(reason.into()))
}

/// The queue lock is already held. A direct ServiceManager::update call
/// takes only the operation lock, so keep that lock from the final marker
/// check through the queue rename. Staging has released its own lock.
pub(crate) fn guard_queue_write(config: &Path) -> ServiceResult<Option<impl Drop + use<>>> {
    let directory = config.join("service");
    let lock = if directory.try_exists()? {
        Some(ownership::lock_directory(&directory)?)
    } else {
        None
    };
    check_ordinary_queue_write(config, None)?;
    Ok(lock)
}

impl ServiceManager {
    /// Skip an automatic activation attempt when the owned daemon reports
    /// work. An inconclusive inspection, an older daemon or a transaction
    /// needing recovery always goes through the usual update checks.
    pub async fn update_busy(&self, pending_digest: &str) -> bool {
        let Ok(layout) = ownership::paths(&self.spec, false) else {
            return false;
        };
        let Ok(Some(owner)) = settled_owner(&layout) else {
            return false;
        };
        // After an interruption the service may already have switched.
        // Repairing its launcher and completing the queue need no shutdown.
        owner.current.executable != layout.generation_executable(pending_digest)
            && owner.current.enabled
            && !owner.current.inhibited
            && matches!(
                self.live(&layout, Some(&owner)).await,
                Ok(Some(status)) if status.admission_open && status.update_busy
            )
    }

    /// Stage an explicitly approved candidate without stopping the daemon.
    pub fn stage_update(&self, expected_sha256: &str) -> ServiceResult<PathBuf> {
        let layout = ownership::paths(&self.spec, false)?;
        let _lock = ownership::lock(&layout)?;
        check_ordinary_queue_write(&layout.identity.config, Some(expected_sha256))?;
        require_no_reservation(&layout)?;
        let manifest = required(&layout)?;
        if !manifest.current.installed {
            return Err(ServiceError::Ownership(
                "owned service is not installed".into(),
            ));
        }
        ownership::stage_executable_with_digest(
            &layout,
            &self.spec.executable,
            Some(expected_sha256),
        )
    }

    /// Resolve and verify a staged executable by its approved digest.
    pub fn staged_update(&self, expected_sha256: &str) -> ServiceResult<PathBuf> {
        let layout = ownership::paths(&self.spec, false)?;
        ownership::verify_staged_executable(&layout, expected_sha256)
    }

    /// Update to the candidate executable in the service spec. A retry resumes
    /// a recorded replacement before considering any newer candidate.
    pub async fn update(&self) -> ServiceResult<ServiceStatus> {
        let layout = ownership::paths(&self.spec, false)?;
        let _lock = ownership::lock(&layout)?;
        setup::require_no_setup(&layout)?;
        chat_import::require_no_chat_import(&layout)?;
        self.verify_cutover(&layout).await?;
        let mut manifest = required(&layout)?;
        if manifest
            .shutdown_ticket
            .as_ref()
            .is_some_and(|ticket| ticket.force)
        {
            return Err(ServiceError::Degraded(
                "recover the explicit forced shutdown before updating the service".into(),
            ));
        }
        let mut update = if let Some(update) = ownership::read_update(&layout)? {
            if matches!(update.phase, Phase::Drain(_)) {
                return Err(ServiceError::Degraded(
                    "finish the explicit drained update first".into(),
                ));
            }
            update.validate(self, &layout)?;
            update
        } else {
            require_no_reservation(&layout)?;
            if manifest.pending.is_some() {
                return Err(ServiceError::Degraded(
                    "recover the pending lifecycle operation before updating the service".into(),
                ));
            }
            let status = self.status_from(&layout, &manifest).await?;
            if !status.installed {
                return Err(ServiceError::Ownership(
                    "owned service is not installed".into(),
                ));
            }
            let executable = self.stage_candidate(&layout)?;
            let contents = self.replacement_contents(&layout, &executable, &manifest.current)?;
            if contents == manifest.current.contents {
                return Ok(status);
            }
            let mut update = PendingUpdate {
                boot: None,
                version: 1,
                before: manifest.clone(),
                candidate: Registration {
                    executable,
                    digest: ownership::hash(contents.as_bytes()),
                    contents,
                    installed: true,
                    enabled: false,
                    inhibited: true,
                },
                restart: status.manager_state == ManagerState::Running,
                phase: Phase::Applying,
            };
            if self.spec.platform == ServicePlatform::Systemd && update.restart {
                let view = self.inspect_manager(&layout, Some(&manifest)).await?;
                lifecycle::check_enabled(&view, &manifest)?;
                update.boot = Some(update.boot_marker(&self.spec.paths)?);
            } else if let Some(queue) = crate::update_queue::UpdateQueue::open(&self.spec.paths)
                .map_err(handover::queue_error)?
                && let Some((_, digest)) =
                    queue.pending_approval().map_err(handover::queue_error)?
                && update.candidate.executable != layout.generation_executable(&digest)
            {
                // A package installer may have started building before a source
                // approval arrived. Queue writes now take this same operation lock.
                return Err(ServiceError::Ownership(
                    "another executable is queued. Finish that update before installing this one"
                        .into(),
                ));
            }
            update.validate(self, &layout)?;
            ownership::save_update(&layout, &update)?;
            update
        };
        if update.phase == Phase::Restoring {
            // A forward repair may already hold the version-3 reservation
            // after an interruption before the service marker was replaced.
            // Even a direct service API call must leave that handoff intact.
            if self.spec.platform == ServicePlatform::Systemd
                && handover::rollback_reserved(&self.spec.paths)?
            {
                return Err(ServiceError::Degraded(
                    "finish the approved forward repair before retrying rollback".into(),
                ));
            }
            if let Err(error) = self.restore_update(&layout, &update).await {
                if self.spec.platform == ServicePlatform::Systemd
                    && update.restart
                    && !matches!(error, ServiceError::Busy(_))
                {
                    return Err(ServiceError::Degraded(format!(
                        "restoring the previous service failed again ({error}). Preserve the journal. If the old daemon cannot read it, see the `--repair-rollback` procedure in the development guide."
                    )));
                }
                return Err(error);
            }
            return Err(ServiceError::Degraded(
                "previous service generation restored after an interrupted update".into(),
            ));
        }

        if update.is_original(&manifest) {
            // Recheck the staged bytes if recovering an interrupted update.
            if let Err(error) = verify_candidate(&layout, &update)
                && manifest.pending.is_none()
            {
                if manifest == update.before {
                    ownership::remove_update(&layout)?;
                    return Err(error);
                }
                return self.fail_update(&layout, &mut update, error).await;
            }
            let mode = if update.boot.is_some() {
                lifecycle::StopMode::Update
            } else {
                lifecycle::StopMode::Normal { force: false }
            };
            if let Err(error) = self.drain_inner(&layout, &mut manifest, mode).await {
                // A clean refusal has already restored admission and the old
                // flags. Keep the update record for every ambiguous outcome.
                if matches!(error, ServiceError::Busy(_)) && manifest == update.before {
                    ownership::remove_update(&layout)?;
                    return Err(ServiceError::Busy(
                        "the daemon could not drain for an update, retry when it is idle".into(),
                    ));
                }
                return Err(error);
            }
        } else if !update.is_candidate(&manifest)? {
            return Err(ServiceError::Ownership(
                "service generation differs from the pending update".into(),
            ));
        }

        // If the installer wins the operation lock on a new boot, the
        // child it is about to start must not try to recover against that
        // same lock. Never advance the marker before shutdown is confirmed.
        if let Some(boot) = &update.boot {
            let active = update.boot_marker(&self.spec.paths)?;
            if active.approval != boot.approval {
                return Err(ServiceError::Ownership(
                    "the queued update approval changed".into(),
                ));
            }
            if active != *boot {
                update.boot = Some(active);
                ownership::save_update(&layout, &update)?;
            }
        }
        match self.apply_update(&layout, &update, &mut manifest).await {
            Ok(status) => {
                ownership::remove_update(&layout)?;
                Ok(status)
            }
            Err(error) => self.fail_update(&layout, &mut update, error).await,
        }
    }

    async fn fail_update(
        &self,
        layout: &Layout,
        update: &mut PendingUpdate,
        error: ServiceError,
    ) -> ServiceResult<ServiceStatus> {
        // A failed owner save can leave the in-memory start already
        // cleared while the persisted candidate is still starting.
        let manifest = required(layout)?;
        // A process may be alive without a socket. Hold the state lock from
        // the manager inspection until the durable rollback marker prevents
        // a scheduled retry from opening admission.
        let mut offline = None;
        if update.boot.is_some() && manifest.pending.as_deref() == Some("starting") {
            offline =
                crate::StateGuard::offline(&self.spec.paths, "the service state is busy").ok();
            if offline.is_none()
                || self
                    .failed_activation_view(layout, &manifest)
                    .await
                    .is_err()
                || ownership::read_update(layout)?.as_ref() != Some(update)
            {
                return Err(ServiceError::Degraded(format!(
                    "the new daemon has not finished starting ({error}). Its service is still enabled. Check `quip daemon status` and retry `quip update --wait`. If the GPU driver is stuck, save your work and reboot."
                )));
            }
        }
        update.phase = Phase::Restoring;
        let restored = async {
            ownership::save_update(layout, update)?;
            drop(offline);
            self.restore_update(layout, update).await
        }
        .await;
        match restored {
            Ok(()) => Err(ServiceError::Lifecycle(format!(
                "service update failed and the previous generation was restored: {error}"
            ))),
            Err(rollback) => Err(ServiceError::Degraded(format!(
                "service update failed ({error}); retry the update to finish restoring the previous generation ({rollback})"
            ))),
        }
    }

    fn stage_candidate(&self, layout: &Layout) -> ServiceResult<PathBuf> {
        let candidate = &self.spec.executable;
        if let Some(digest) = generation_digest(candidate)
            && *candidate == layout.generation_executable(digest)
        {
            return ownership::verify_staged_executable(layout, digest);
        }
        ownership::stage_executable(layout, candidate)
    }

    async fn apply_update(
        &self,
        layout: &Layout,
        update: &PendingUpdate,
        manifest: &mut Manifest,
    ) -> ServiceResult<ServiceStatus> {
        verify_candidate(layout, update)?;
        if update.is_original(manifest) || manifest.pending.as_deref() == Some("installing") {
            let _offline = crate::StateGuard::acquire(&self.spec.paths)
                .map_err(|error| ServiceError::Busy(error.to_string()))?;
            if update.is_original(manifest) {
                ownership::check_registration(layout, manifest)?;
                *manifest = Manifest {
                    current: update.candidate.clone(),
                    previous: Some(update.before.current.clone()),
                    generation: update.destination()?,
                    pending: Some("installing".into()),
                    shutdown_ticket: None,
                    operation_before: None,
                    ..manifest.clone()
                };
                ownership::save(layout, manifest)?;
            }
            let registration = recovery_registration(layout, manifest, Some(&update.before))?;
            let manager = self.inspect_manager(layout, Some(manifest)).await?;
            if manager.state == ManagerState::Running {
                return Err(ServiceError::Busy(
                    "a service process appeared during executable replacement".into(),
                ));
            }
            self.unload_manager(layout, manifest).await?;
            if registration == RegistrationFile::Previous {
                ownership::activate_file(layout, &manifest.current, false)?;
            }
            self.reload_manager(layout).await?;
            manifest.pending = None;
            ownership::save(layout, manifest)?;
        }
        if update.restart {
            return self
                .start_managed(layout, manifest, update.boot.is_some())
                .await;
        }
        if manifest.pending.is_some() {
            return Err(ServiceError::Degraded(
                "the candidate has an unexpected pending lifecycle operation".into(),
            ));
        }
        self.restore_policy(layout, manifest, &update.before.current)
            .await
    }

    async fn restore_policy(
        &self,
        layout: &Layout,
        manifest: &mut Manifest,
        before: &Registration,
    ) -> ServiceResult<ServiceStatus> {
        ownership::check_registration(layout, manifest)?;
        if before.enabled {
            self.check_journal_start()?;
        }
        manifest.current.enabled = before.enabled;
        manifest.current.inhibited = before.inhibited;
        ownership::save(layout, manifest)?;
        if before.enabled {
            self.enable_manager(layout, manifest).await?;
        } else {
            self.disable_manager(layout).await?;
        }
        self.status_from(layout, manifest).await
    }

    async fn restore_update(&self, layout: &Layout, update: &PendingUpdate) -> ServiceResult<()> {
        // The first error can occur after a durable rename but before fsync
        // completes, so inspect the authoritative on-disk manifest again.
        let mut manifest = required(layout)?;
        if update.is_candidate(&manifest)? {
            if update.boot.is_some()
                && matches!(
                    manifest.pending.as_deref(),
                    Some("starting" | "start_failed")
                )
            {
                self.restore_failed_activation(layout, update, &mut manifest)
                    .await?;
            } else {
                if !matches!(
                    manifest.pending.as_deref(),
                    Some("installing" | "rolling_back")
                ) {
                    self.stop_inner(layout, &mut manifest, false).await?;
                }
                let _offline = crate::StateGuard::acquire(&self.spec.paths)
                    .map_err(|error| ServiceError::Busy(error.to_string()))?;
                self.restore_install(layout, &manifest, Some(&update.before))
                    .await?;
            }
            manifest = required(layout)?;
        } else if !update.is_original(&manifest) {
            return Err(ServiceError::Ownership(
                "cannot restore an update over a different service generation".into(),
            ));
        }
        if update.restart {
            // Both managers can lose the updater after start_failed was
            // recorded but before the failed activation was drained. A
            // plain start refuses that record, even on the next retry.
            self.resume_predecessor(layout, update, &mut manifest)
                .await?;
            self.start_inner(layout, &mut manifest).await?;
        } else {
            self.restore_policy(layout, &mut manifest, &update.before.current)
                .await?;
        }
        ownership::remove_update(layout)
    }

    // A failed restart can itself be interrupted between recording the
    // inhibition, stopping the process and putting back the original flags.
    // The update marker outlives all three operations.
    async fn resume_predecessor(
        &self,
        layout: &Layout,
        update: &PendingUpdate,
        manifest: &mut Manifest,
    ) -> ServiceResult<()> {
        let original = &update.before;
        if self.spec.platform == ServicePlatform::Launchd {
            let digest = staged_digest(layout, &original.current.executable).ok_or_else(|| {
                ServiceError::Ownership("missing original service executable digest".into())
            })?;
            ownership::verify_staged_executable(layout, digest)?;
        }
        // The unit stayed enabled while the predecessor stopped. Once the
        // update is rolling back, only the exact, fully stopped state may
        // return to the ordinary start path.
        if update.boot.is_some() {
            let mut expected = original.clone();
            expected.current.inhibited = true;
            if *manifest == expected {
                self.require_settled(layout, manifest).await?;
                *manifest = original.clone();
            }
        }
        let mut stopped = original.current.clone();
        stopped.enabled = false;
        stopped.inhibited = true;
        let expected = Manifest {
            current: manifest.current.clone(),
            pending: manifest.pending.clone(),
            operation_before: manifest.operation_before.clone(),
            shutdown_ticket: manifest.shutdown_ticket.clone(),
            ..original.clone()
        };
        let valid = match manifest.pending.as_deref() {
            None => manifest.operation_before.is_none() && manifest.shutdown_ticket.is_none(),
            Some("starting") => {
                manifest.current == original.current
                    && manifest.operation_before.is_some()
                    && manifest.shutdown_ticket.is_none()
            }
            Some("start_failed") => {
                manifest.current == stopped
                    && manifest.operation_before.is_some()
                    && manifest.shutdown_ticket.is_none()
            }
            Some("stopping" | "committing_stop" | "restoring_stop") => {
                manifest.operation_before.as_ref() == Some(&stopped)
                    && manifest.current == stopped
                    && (manifest.pending.as_deref() == Some("stopping")
                        || manifest.shutdown_ticket.is_some())
            }
            _ => false,
        };
        if *manifest != expected
            || (manifest.current != original.current && manifest.current != stopped)
            || manifest
                .operation_before
                .as_ref()
                .is_some_and(|prior| prior != &stopped && prior != &original.current)
            || !valid
        {
            return Err(ServiceError::Ownership(
                "the pending restart differs from the previous service generation".into(),
            ));
        }
        if matches!(
            manifest.pending.as_deref(),
            Some("start_failed" | "stopping" | "committing_stop" | "restoring_stop")
        ) {
            // Never discard a shutdown ticket or skip checking its receipt.
            self.stop_inner(layout, manifest, false).await?;
        }
        // A stop clears operation_before. Preserve the approved restart
        // policy across another failed start, even after that durable save.
        manifest.operation_before = Some(original.current.clone());
        Ok(())
    }
}

fn verify_candidate(layout: &Layout, update: &PendingUpdate) -> ServiceResult<()> {
    let digest = generation_digest(&update.candidate.executable).expect("validated digest");
    ownership::verify_staged_executable(layout, digest)?;
    Ok(())
}
