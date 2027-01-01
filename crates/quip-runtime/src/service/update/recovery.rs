//! Restore the original service when an ordinary update lost its daemon
//! before publication. A failed shutdown never authorizes a replacement.
use super::*;
use crate::update_queue::UpdateQueue;

fn mismatch() -> ServiceError {
    ServiceError::Ownership(
        "cannot restore the interrupted update without its original service, queue and shutdown record".into(),
    )
}

impl ServiceManager {
    /// A failed launchd restart can leave the *original* service disabled
    /// halfway through rollback. An automatic check may finish just that
    /// restart. Never discover, publish, or consume a queued update here.
    pub async fn resume_failed_launchd_restart(&self) -> ServiceResult<()> {
        if self.spec.platform != ServicePlatform::Launchd {
            return Ok(());
        }
        let Some(queue) = UpdateQueue::open(&self.spec.paths).map_err(handover::queue_error)?
        else {
            return Ok(());
        };
        let Some(claim) = queue
            .claim(|digest| self.staged_update(digest))
            .map_err(handover::queue_error)?
        else {
            return Ok(());
        };
        let layout = ownership::paths(&self.spec, false)?;
        let _lock = ownership::lock(&layout)?;
        setup::require_no_setup(&layout)?;
        chat_import::require_no_chat_import(&layout)?;
        self.verify_cutover(&layout).await?;
        let Some(update) = ownership::read_update(&layout)? else {
            return Ok(());
        };
        let owner = required(&layout)?;
        if update.phase != Phase::Restoring
            || !update.restart
            || update.candidate.executable != claim.candidate().executable
            || !update.is_original(&owner)
            || owner.shutdown_ticket.is_some()
        {
            return Ok(());
        }
        update.validate(self, &layout)?;
        // A retry can itself be interrupted while unloading the failed
        // job, immediately after unload, or just before enabling it.
        // resume_predecessor checks the entire owner at each of these cuts.
        match owner.pending.as_deref() {
            Some("start_failed" | "stopping" | "starting") => {}
            None if !owner.current.enabled && owner.current.inhibited => {}
            _ => return Ok(()),
        }
        // No automatic shutdown. A live or ambiguous process needs the
        // normal, explicit update path and its lifecycle checks.
        let view = self.inspect_manager(&layout, Some(&owner)).await?;
        view.check_session(&owner.current)?;
        if !matches!(view.state, ManagerState::Stopped | ManagerState::Unloaded)
            || self.live(&layout, Some(&owner)).await?.is_some()
        {
            return Ok(());
        }
        self.restore_update(&layout, &update).await
    }

    /// A scheduled retry is safe to inhibit only when systemd has no
    /// process or job and the exact candidate still owns the unit.
    pub(in crate::service) async fn failed_activation_view(
        &self,
        layout: &Layout,
        owner: &Manifest,
    ) -> ServiceResult<manager::ManagerView> {
        let view = self.inspect_recovery(layout, owner).await?;
        view.check_policy(owner, false)?;
        ownership::check_registration(layout, owner)?;
        let update = ownership::read_update(layout)?.ok_or_else(mismatch)?;
        update.validate(self, layout)?;
        if update.boot.is_none() || !update.is_candidate(owner)? || required(layout)? != *owner {
            return Err(mismatch());
        }
        let mut starting = owner.clone();
        if owner.pending.as_deref() == Some("start_failed") {
            if update.phase != Phase::Restoring || !owner.current.inhibited {
                return Err(mismatch());
            }
            starting.pending = Some("starting".into());
            starting.current.inhibited = false;
        }
        if starting.pending.as_deref() != Some("starting") {
            return Err(mismatch());
        }
        update.boot_registration(layout, &starting)?;
        Ok(view)
    }

    /// Keep the state locked across inhibition and rollback. The next
    /// managed start observes the inhibition and exits successfully, so
    /// Restart=on-failure stops scheduling attempts without a kill.
    pub(super) async fn restore_failed_activation(
        &self,
        layout: &Layout,
        update: &PendingUpdate,
        owner: &mut Manifest,
    ) -> ServiceResult<()> {
        let _offline = crate::StateGuard::offline(&self.spec.paths, "the service state is busy")
            .map_err(|error| ServiceError::Busy(error.to_string()))?;
        let view = self.failed_activation_view(layout, owner).await?;
        if update.phase != Phase::Restoring
            || ownership::read_update(layout)?.as_ref() != Some(update)
        {
            return Err(mismatch());
        }
        if view.state == ManagerState::Restarting {
            owner.current.inhibited = true;
            owner.pending = Some("start_failed".into());
            ownership::save(layout, owner)?;
            let deadline = tokio::time::Instant::now() + lifecycle::OPERATION_TIMEOUT;
            loop {
                match self.inspect_recovery(layout, owner).await {
                    Ok(view) => {
                        view.check_policy(owner, false)?;
                        if view.state == ManagerState::Stopped {
                            break;
                        }
                    }
                    Err(ServiceError::ManagerTransition(_)) => {}
                    Err(error) => return Err(error),
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(ServiceError::Busy(
                        "systemd is still retrying the failed activation. Check the service log and retry `quip update --wait`.".into(),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
        self.require_settled(layout, owner).await?;
        ownership::check_registration(layout, owner)?;
        if required(layout)? != *owner || ownership::read_update(layout)?.as_ref() != Some(update) {
            return Err(mismatch());
        }
        self.restore_install(layout, owner, Some(&update.before))
            .await
    }

    /// An explicit start can repair older installations that disabled the
    /// unit before committing shutdown. Both locks are nonblocking. The
    /// queue claim is deliberately dropped without consuming the update.
    pub(in crate::service) async fn recover_interrupted_start(
        &self,
        layout: &Layout,
    ) -> ServiceResult<()> {
        if self.spec.platform != ServicePlatform::Systemd {
            return Ok(());
        }
        let Some(update) = ownership::read_update(layout)? else {
            return Ok(());
        };
        if update.phase != Phase::Applying || !update.restart {
            return Ok(());
        }
        let owner = required(layout)?;
        if !update.is_original(&owner)
            || !(owner.pending.as_deref() == Some("committing_stop") || owner == update.before)
        {
            return Ok(());
        }
        update.validate(self, layout)?;
        require_no_reservation(layout)?;
        let queue = UpdateQueue::open(&self.spec.paths)
            .map_err(handover::queue_error)?
            .ok_or_else(mismatch)?;
        let claim = queue
            .claim(|digest| ownership::verify_staged_executable(layout, digest))
            .map_err(handover::queue_error)?
            .ok_or_else(mismatch)?;
        let approved = claim.candidate();
        if approved.executable != update.candidate.executable {
            return Err(mismatch());
        }
        let launcher = approved.install_path.as_deref().ok_or_else(mismatch)?;
        let _offline =
            crate::StateGuard::offline(&self.spec.paths, "another daemon owns the service state")
                .map_err(|error| ServiceError::Busy(error.to_string()))?;
        let enabled = self.check_offline_unit(layout, &owner).await?;
        self.check_journal_start()?;
        handover::preflight(&self.spec.paths)?;
        if !Self::matches_registration(self.spec.platform, layout, &owner.current)? {
            return Err(mismatch());
        }
        ownership::check_registration(layout, &owner)?;
        handover::verify_original(layout, &update.before.current, launcher)?;
        let (receipt, bytes) = crate::lifecycle::receipt_document(&self.spec.paths)
            .map_err(|error| ServiceError::Degraded(error.to_string()))?
            .ok_or_else(mismatch)?;
        let ticket = &receipt.operation.ticket;
        if ticket.force
            || receipt.operation.phase != ShutdownPhase::Failed
            || receipt.identity.service_id.as_deref() != Some(&layout.identity.service_id)
            || receipt.identity.executable != owner.current.executable
        {
            return Err(mismatch());
        }
        let mut expected = update.before.clone();
        expected.operation_before = Some(expected.current.clone());
        expected.pending = Some("committing_stop".into());
        expected.shutdown_ticket = Some(ticket.clone());
        let archive = layout
            .directory
            .join(format!("failed-shutdown-{}.json", ticket.operation_id));
        if let Some(boot) = &update.boot {
            if boot.approval != Some(approved.id) || !enabled {
                return Err(mismatch());
            }
        } else {
            expected.current.enabled = false;
        }
        expected.current.inhibited = true;
        let evidence = serde_json::to_vec(&(approved.id, &update, &expected, &bytes))?;
        if owner == update.before {
            // A retry after saving the owner must match the archived failure.
            let saved = ownership::read_private(&archive, ownership::MAX_MANIFEST_BYTES)?;
            if !enabled || saved != evidence {
                return Err(mismatch());
            }
        } else if owner == expected {
            ownership::archive_recovery(&archive, &evidence)?;
            if !enabled {
                self.enable_manager(layout, &owner).await?;
            }
        } else {
            return Err(mismatch());
        }
        self.require_settled(layout, &owner).await?;
        ownership::check_registration(layout, &owner)?;
        if required(layout)? != owner || ownership::read_update(layout)?.as_ref() != Some(&update) {
            return Err(mismatch());
        }
        ownership::save(layout, &update.before)?;
        ownership::remove_update(layout)
    }
}

impl ServiceManager {
    /// Called by the registered process before opening the journal. A new
    /// kernel boot proves that no task from the old invocation survived.
    /// The same boot, an explicit drain or a deliberate stop cannot opt in.
    pub async fn recover_after_reboot(&self, service_id: &str) -> ServiceResult<()> {
        if self.spec.platform != ServicePlatform::Systemd {
            return Ok(());
        }
        let layout = ownership::paths(&self.spec, false)?;
        let Some(update) = ownership::read_update(&layout)? else {
            return Ok(());
        };
        let Some(boot) = &update.boot else {
            return Ok(());
        };
        if update.phase != Phase::Applying || boot.boot_id == quip_tools::process::current_boot()? {
            return Ok(());
        }
        let _lock = ownership::lock(&layout)?;
        let owner = required(&layout)?;
        if layout.identity.service_id != service_id
            || ownership::read_update(&layout)?.as_ref() != Some(&update)
        {
            return Err(mismatch());
        }
        update.validate(self, &layout)?;
        setup::require_no_setup(&layout)?;
        chat_import::require_no_chat_import(&layout)?;
        self.verify_cutover_start(&layout).await?;
        require_no_reservation(&layout)?;
        let queue = UpdateQueue::open(&self.spec.paths)
            .map_err(handover::queue_error)?
            .ok_or_else(mismatch)?;
        let claim = queue
            .claim(|digest| ownership::verify_staged_executable(&layout, digest))
            .map_err(handover::queue_error)?;
        let approved = claim.as_ref().map(|claim| claim.candidate());
        if approved.map(|entry| entry.id) != boot.approval
            || approved.is_some_and(|entry| entry.executable != update.candidate.executable)
        {
            return Err(mismatch());
        }
        let _offline = crate::StateGuard::offline(&self.spec.paths, "the service state is busy")
            .map_err(|error| ServiceError::Busy(error.to_string()))?;
        let restored = update.boot_registration(&layout, &owner)?;
        let executable = &restored.current.executable;
        if self.spec.executable != *executable
            || !Self::matches_registration(self.spec.platform, &layout, &restored.current)?
        {
            return Err(mismatch());
        }
        handover::preflight(&self.spec.paths)?;
        let view = self.inspect_manager(&layout, Some(&restored)).await?;
        lifecycle::check_enabled(&view, &restored)?;
        let pid = std::process::id();
        if view.state != ManagerState::Running || view.pid != Some(pid) {
            return Err(mismatch());
        }
        handover::process_image(
            executable,
            generation_digest(executable).ok_or_else(mismatch)?,
            pid,
        )?;
        if required(&layout)? != owner || ownership::read_update(&layout)?.as_ref() != Some(&update)
        {
            return Err(mismatch());
        }
        ownership::check_registration(&layout, &restored)?;
        // The last receipt may be absent or still refer to an earlier
        // shutdown. Preserve it as found. Never synthesize a stopped receipt.
        let receipt = crate::lifecycle::receipt_document(&self.spec.paths)
            .map_err(|error| ServiceError::Degraded(error.to_string()))?
            .map(|(_, text)| text);
        let record = serde_json::to_vec(&(&update, &owner, receipt))?;
        let archive = layout
            .directory
            .join(format!("interrupted-{}.json", ownership::hash(&record)));
        ownership::archive_recovery(&archive, &record)?;
        ownership::save(&layout, &restored)?;
        ownership::remove_update(&layout)
    }
}

impl PendingUpdate {
    // Package installations replace the service directly. A source update
    // holds its queue claim across the entire service transaction.
    pub(super) fn boot_marker(&self, paths: &RuntimePaths) -> ServiceResult<UpdateBoot> {
        let queued = UpdateQueue::open(paths)
            .map_err(handover::queue_error)?
            .ok_or_else(mismatch)?
            .pending_approval()
            .map_err(handover::queue_error)?;
        if queued.as_ref().is_some_and(|(_, digest)| {
            generation_digest(&self.candidate.executable) != Some(digest.as_str())
        }) {
            return Err(mismatch());
        }
        Ok(UpdateBoot {
            boot_id: quip_tools::process::current_boot()?,
            approval: queued.map(|(id, _)| id),
        })
    }

    /// A reboot can fall on either side of the atomic unit file rename.
    /// Only the exact registration systemd actually launched may proceed.
    fn boot_registration(&self, layout: &Layout, owner: &Manifest) -> ServiceResult<Manifest> {
        let mut expected = self.before.clone();
        if self.is_original(owner) {
            match owner.pending.as_deref() {
                Some("stopping" | "committing_stop") => {
                    if owner.shutdown_ticket.as_ref().is_none_or(|t| t.force)
                        || (owner.pending.as_deref() == Some("committing_stop")
                            && !owner.current.inhibited)
                    {
                        return Err(mismatch());
                    }
                    expected.operation_before = Some(expected.current.clone());
                    expected.shutdown_ticket.clone_from(&owner.shutdown_ticket);
                    expected.pending.clone_from(&owner.pending);
                    expected.current.inhibited = owner.current.inhibited;
                }
                None => expected.current.inhibited = owner.current.inhibited,
                _ => return Err(mismatch()),
            }
            if &expected != owner {
                return Err(mismatch());
            }
            ownership::check_registration(layout, owner)?;
            return Ok(self.before.clone());
        }
        expected.previous = Some(self.before.current.clone());
        expected.current = self.candidate.clone();
        expected.generation = self.destination()?;
        match owner.pending.as_deref() {
            Some("installing") => expected.pending = Some("installing".into()),
            Some("starting") => {
                expected.pending = Some("starting".into());
                expected.operation_before = Some(self.candidate.clone());
                expected.current.enabled = true;
                expected.current.inhibited = false;
            }
            None if owner.current.enabled => {
                expected.current.enabled = true;
                expected.current.inhibited = false;
            }
            None => {}
            _ => return Err(mismatch()),
        }
        if &expected != owner {
            return Err(mismatch());
        }
        match recovery_registration(layout, owner, Some(&self.before))? {
            RegistrationFile::Previous if owner.pending.as_deref() == Some("installing") => {
                Ok(self.before.clone())
            }
            RegistrationFile::Current => {
                expected.current.enabled = true;
                expected.current.inhibited = false;
                expected.pending = None;
                expected.operation_before = None;
                Ok(expected)
            }
            _ => Err(mismatch()),
        }
    }
}

impl ServiceManager {
    /// Once the recovered daemon is ready, finish a queued PATH switch.
    /// An uninterrupted update still holds its claim and does this itself.
    /// Never initiate a daemon replacement from this callback.
    pub fn finish_ready_launcher(
        &self,
        publish: impl FnOnce(&Path, &Path, Option<&std::fs::Metadata>) -> std::io::Result<()>,
    ) -> ServiceResult<()> {
        use std::{fs, io, os::unix::fs::MetadataExt};

        if self.spec.platform != ServicePlatform::Systemd {
            return Ok(());
        }
        let layout = ownership::paths(&self.spec, false)?;
        let exe = &self.spec.executable;
        let Some(digest) = staged_digest(&layout, exe) else {
            return Ok(());
        };
        let Some(queue) = UpdateQueue::open(&self.spec.paths).map_err(handover::queue_error)?
        else {
            return Ok(());
        };
        let Some((id, pending)) = queue.pending_approval().map_err(handover::queue_error)? else {
            return Ok(());
        };
        if pending != digest || settled_owner(&layout)?.is_none() {
            return Ok(());
        }
        let claim = match queue.claim(|digest| ownership::verify_staged_executable(&layout, digest))
        {
            Ok(Some(claim)) => claim,
            Ok(None) | Err(crate::update_queue::UpdateQueueError::Busy) => return Ok(()),
            Err(error) => return Err(handover::queue_error(error)),
        };
        let approved = claim.candidate();
        let Some(path) = &approved.install_path else {
            return Ok(());
        };
        let _lock = ownership::lock(&layout)?;
        require_no_reservation(&layout)?;
        let owner = settled_owner(&layout)?.ok_or_else(mismatch)?;
        let directory = path.parent().ok_or_else(mismatch)?;
        if approved.id != id
            || approved.executable != *exe
            || owner.current.executable != *exe
            || !owner.current.enabled
            || owner.current.inhibited
            || directory.starts_with(&layout.directory)
            || directory.canonicalize()? != directory
        {
            return Err(mismatch());
        }
        // Ordinary updates accept a missing PATH entry, a binary copy or a
        // relative link. Keep the original lstat for the CLI's rename check.
        let before = match fs::symlink_metadata(path) {
            Ok(entry) => Some(entry),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if let Some(entry) = &before {
            if entry.uid() != layout.identity.uid || entry.nlink() != 1 {
                return Err(mismatch());
            }
            let target = entry
                .is_symlink()
                .then(|| path.canonicalize())
                .transpose()?;
            let matches = |executable: &Path, digest: &str| -> ServiceResult<bool> {
                if let Some(target) = &target {
                    return Ok(target == executable);
                }
                Ok(entry.is_file()
                    && entry.len() == fs::metadata(executable)?.len()
                    && ownership::verify_launcher(path, digest).is_ok())
            };
            if !matches(exe, digest)? {
                let previous = &owner.previous.as_ref().ok_or_else(mismatch)?.executable;
                let prior = staged_digest(&layout, previous).ok_or_else(mismatch)?;
                if !matches(previous, prior)? {
                    return Err(mismatch());
                }
                ownership::verify_staged_executable(&layout, prior)?;
            }
        }
        if before.as_ref().is_some_and(fs::Metadata::is_symlink) && fs::read_link(path)? == *exe {
            // A previous rename may have succeeded before the directory sync.
            fs::File::open(directory)?.sync_all()?;
        } else {
            publish(path, exe, before.as_ref())?;
        }
        drop(_lock);
        claim.complete().map_err(handover::queue_error)
    }
}
