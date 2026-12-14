//! Replace an owned service binary under the same lock as lifecycle commands.

use super::*;

pub(super) mod handover;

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
#[serde(deny_unknown_fields)]
pub(super) struct PendingUpdate {
    version: u32,
    before: Manifest,
    candidate: Registration,
    restart: bool,
    phase: Phase,
}

impl PendingUpdate {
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
            || self.before.shutdown_ticket.is_some()
            || self.before.operation_before.is_some()
            || !self.before.current.installed
            || (self.restart && (!self.before.current.enabled || self.before.current.inhibited))
            || !self.candidate.installed
            || self.candidate.enabled != matches!(self.phase, Phase::Drain(_))
            || !self.candidate.inhibited
            || *executable != layout.generation_executable(digest)
            || self.candidate.contents != manager.render(layout, executable)?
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
    Ok(())
}

impl ServiceManager {
    /// Stage an explicitly approved candidate without stopping the daemon.
    pub fn stage_update(&self, expected_sha256: &str) -> ServiceResult<PathBuf> {
        let layout = ownership::paths(&self.spec, false)?;
        let _lock = ownership::lock(&layout)?;
        if ownership::read_update(&layout)?
            .is_some_and(|update| matches!(update.phase, Phase::Drain(_)))
        {
            return Err(ServiceError::Degraded(
                "finish the explicit drained update first".into(),
            ));
        }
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
            let contents = self.render(&layout, &executable)?;
            if contents == manifest.current.contents {
                return Ok(status);
            }
            let update = PendingUpdate {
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
            update.validate(self, &layout)?;
            ownership::save_update(&layout, &update)?;
            update
        };
        if update.phase == Phase::Restoring {
            self.restore_update(&layout, &update).await?;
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
            if let Err(error) = self.stop_inner(&layout, &mut manifest, false).await {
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
        update.phase = Phase::Restoring;
        let restored = async {
            ownership::save_update(layout, update)?;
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
            return self.start_inner(layout, manifest).await;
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
            manifest = required(layout)?;
        } else if !update.is_original(&manifest) {
            return Err(ServiceError::Ownership(
                "cannot restore an update over a different service generation".into(),
            ));
        }
        if update.restart {
            self.start_inner(layout, &mut manifest).await?;
        } else {
            self.restore_policy(layout, &mut manifest, &update.before.current)
                .await?;
        }
        ownership::remove_update(layout)
    }
}

fn verify_candidate(layout: &Layout, update: &PendingUpdate) -> ServiceResult<()> {
    let digest = generation_digest(&update.candidate.executable).expect("validated digest");
    ownership::verify_staged_executable(layout, digest)?;
    Ok(())
}
