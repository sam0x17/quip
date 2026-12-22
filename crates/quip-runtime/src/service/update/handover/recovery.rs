//! Offline recovery of a failed drain or ordinary rollback. Abandonment
//! cannot publish. Repairs cannot run a predecessor or write the journal.
use super::*;

pub(super) mod retry;
use crate::{settings::AppliedSettings, update_queue::DrainClaim};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryKind {
    Abandon,
    Repair,
    /// The predecessor is back in place but cannot reopen the journal.
    Rollback,
}

#[derive(Clone, Copy)]
pub struct DrainRecovery<'a> {
    pub kind: RecoveryKind,
    pub prior: CommandId,
    /// For rollback recovery this is the failed ordinary candidate's digest.
    /// Only drained updates have a prior drain proof.
    pub proof: &'a str,
}

/// An ordinary update carries no drain decision. Archive its exact queue
/// identity alongside the original service update, without inventing a
/// shutdown ticket, instance or drain approval.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ordinary {
    approval: CommandId,
    launcher: PathBuf,
    directory: (u64, u64),
}

/// The recovery reservation binds the complete failed decision and owner,
/// including any unresolved ticket. The archive survives queue completion.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Archive {
    kind: RecoveryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ordinary: Option<Ordinary>,
    approval: CommandId,
    sha256: String,
    source: PathBuf,
    update: PendingUpdate,
    owner: Manifest,
    closed: bool,
    entry: (u64, u64, i64, i64),
    applied: AppliedSettings,
    journal: (u64, u64),
    #[serde(default, skip_serializing_if = "Option::is_none")]
    receipt: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    retry_delay: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pause_sha256: Option<String>,
}

fn archive_path(layout: &Layout, id: CommandId) -> PathBuf {
    layout.directory.join(format!("recovery-{id}.json"))
}

fn journal_identity(layout: &Layout) -> ServiceResult<(u64, u64)> {
    let paths = RuntimePaths::new(&layout.identity.state, &layout.identity.config)?;
    let file = ownership::open_private(&paths.database())?.metadata()?;
    Ok((file.dev(), file.ino()))
}

impl Drain {
    pub(super) fn check_archive(&self, layout: &Layout) -> ServiceResult<()> {
        if self.recovery.is_some() {
            self.archive(layout)?;
        }
        Ok(())
    }

    fn archive(&self, layout: &Layout) -> ServiceResult<Archive> {
        let bytes = ownership::read_private(
            &archive_path(layout, self.approval),
            ownership::MAX_MANIFEST_BYTES,
        )?;
        if Some(&ownership::hash(&bytes)) != self.recovery.as_ref() {
            return Err(mismatch());
        }
        let record: Archive = serde_json::from_slice(&bytes)?;
        // Keep following the same database through activation and managed
        // startup. In-place writes and WAL checkpoints remain legitimate.
        if record.approval != self.approval
            || record.sha256 != self.sha256
            || record.source != self.source
            || record.pause_sha256 != self.pause_sha256
            || record.journal != journal_identity(layout)?
            || (record.kind == RecoveryKind::Abandon && self.step != Step::Recovering)
        {
            return Err(mismatch());
        }
        Ok(record)
    }
}

impl Archive {
    /// The applied record can still refer to the original daemon if a new
    /// generation failed before recording readiness. Follow verified earlier
    /// repairs so a second failure cannot reintroduce an older executable.
    fn check_history(&self, layout: &Layout) -> ServiceResult<()> {
        let record = &self.applied;
        let daemon = &record.daemon;
        if record.has_overrides
            || daemon.service_id.as_deref() != Some(layout.identity.service_id.as_str())
        {
            return Err(mismatch());
        }
        let mut update = self.update.clone();
        let mut known = false;
        loop {
            let Phase::Drain(prior) = &update.phase else {
                return Err(mismatch());
            };
            if self.kind == RecoveryKind::Repair
                && (self.sha256 == prior.sha256
                    || generation_digest(&update.before.current.executable)
                        == Some(self.sha256.as_str()))
            {
                return Err(mismatch());
            }
            if prior.step == Step::Starting
                && daemon.executable == update.candidate.executable
                && record.captured.as_ref() == Some(prior.target())
            {
                known = true;
            }
            if prior.recovery.is_none() {
                if known
                    || (daemon.executable == update.before.current.executable
                        && daemon.instance_id == prior.instance
                        && record.captured.as_ref() == Some(&prior.settings))
                {
                    return Ok(());
                }
                return Err(mismatch());
            }
            let previous = prior.archive(layout)?;
            if previous.kind == RecoveryKind::Rollback {
                // A later repair must not reintroduce the failed ordinary
                // candidate or the incompatible original generation.
                if previous.before()? != update.before
                    || (!known && self.applied != previous.applied)
                    || layout.generation_executable(&self.sha256)
                        == previous.update.candidate.executable
                {
                    return Err(mismatch());
                }
                return Ok(());
            }
            if previous.kind != RecoveryKind::Repair
                || previous.update.destination()? != update.before.generation
            {
                return Err(mismatch());
            }
            update = previous.update;
        }
    }

    fn prior(&self) -> ServiceResult<&Drain> {
        match &self.update.phase {
            Phase::Drain(drain) => Ok(drain),
            _ => Err(mismatch()),
        }
    }

    /// Reconstruct the only eligible owner, including every temporary flag.
    /// This never normalizes an unrelated or partially published operation.
    fn before(&self) -> ServiceResult<Manifest> {
        let old = &self.update;
        let mut expected = old.before.clone();
        match self.kind {
            RecoveryKind::Rollback => {
                if self.ordinary.is_none()
                    || self.closed
                    || !old.restart
                    || old.phase != Phase::Restoring
                    || self.owner != expected
                {
                    return Err(mismatch());
                }
                Ok(expected)
            }
            RecoveryKind::Abandon => {
                let drain = self.prior()?;
                let ticket = self.owner.shutdown_ticket.as_ref().ok_or_else(mismatch)?;
                if drain.step != Step::Install
                    || drain.recovery.is_some()
                    || self.closed
                    || ticket.force
                    || ticket.instance_id != drain.instance
                    || !matches!(
                        self.owner.pending.as_deref(),
                        Some("stopping" | "committing_stop")
                    )
                    || (self.owner.pending.as_deref() == Some("committing_stop")
                        && !self.owner.current.inhibited)
                    || self.entry != drain.entry
                    || self.source != drain.source
                    || self.sha256 != drain.sha256
                {
                    return Err(mismatch());
                }
                expected.operation_before = Some(expected.current.clone());
                expected.current.inhibited = self.owner.current.inhibited;
                expected.pending.clone_from(&self.owner.pending);
                expected.shutdown_ticket = Some(ticket.clone());
                if self.owner != expected {
                    return Err(mismatch());
                }
                Ok(old.before.clone())
            }
            RecoveryKind::Repair => {
                let drain = self.prior()?;
                if drain.step != Step::Starting || self.source == drain.source {
                    return Err(mismatch());
                }
                expected.version = 2;
                expected.generation = old.destination()?;
                expected.drained_generation = Some(expected.generation);
                expected.previous = Some(old.before.current.clone());
                expected.current = old.candidate.clone();
                expected.current.inhibited = false;
                let mut starting = expected.clone();
                starting.pending = Some("starting".into());
                starting.operation_before = Some(old.candidate.clone());
                if self.owner != expected && self.owner != starting {
                    starting.operation_before = Some(expected.current.clone());
                    if self.owner != starting {
                        return Err(mismatch());
                    }
                }
                Ok(expected)
            }
        }
    }

    fn replacement(
        &self,
        manager: &ServiceManager,
        layout: &Layout,
    ) -> ServiceResult<PendingUpdate> {
        let (stamp, install_path, directory, instance) = match (&self.ordinary, self.kind) {
            (Some(record), RecoveryKind::Rollback) => (
                record.approval,
                record.launcher.clone(),
                record.directory,
                self.applied.daemon.instance_id,
            ),
            (None, RecoveryKind::Abandon | RecoveryKind::Repair) => {
                let prior = self.prior()?;
                (
                    prior.approval,
                    prior.install_path.clone(),
                    prior.directory,
                    prior.instance,
                )
            }
            _ => return Err(mismatch()),
        };
        let executable = layout.generation_executable(&self.sha256);
        let before = self.before()?;
        let contents = manager.replacement_contents(layout, &executable, &before.current)?;
        let update = PendingUpdate {
            boot: None,
            version: 1,
            before,
            candidate: Registration {
                executable,
                digest: ownership::hash(contents.as_bytes()),
                contents,
                installed: true,
                enabled: true,
                inhibited: true,
            },
            restart: false,
            phase: Phase::Drain(Box::new(Drain {
                step: Step::Recovering,
                approval: self.approval,
                sha256: self.sha256.clone(),
                source: self.source.clone(),
                entry: self.entry,
                stamp: Some(stamp),
                install_path,
                directory,
                instance,
                settings: policy(layout)?,
                unpin: None,
                recovery: Some(ownership::hash(&serde_json::to_vec(self)?)),
                pause_sha256: self.pause_sha256.clone(),
            })),
        };
        update.validate(manager, layout)?;
        Ok(update)
    }
}

#[cfg(test)]
fn interrupt(stage: u8) -> ServiceResult<()> {
    if RECOVERY_AT.get() == stage {
        RECOVERY_AT.set(0);
        return Err(ServiceError::Degraded("interrupted recovery".into()));
    }
    Ok(())
}

impl ServiceManager {
    pub(super) async fn recover_offline(
        &self,
        layout: &Layout,
        request: DrainRequest<'_>,
        recovery: DrainRecovery<'_>,
        claim: &mut DrainClaim<'_>,
        publish: impl FnOnce(&Path, &Metadata) -> io::Result<()>,
    ) -> ServiceResult<DrainResponse> {
        let DrainRequest {
            approval,
            digest,
            launcher,
            expected,
            ..
        } = request;
        let repair = recovery.kind != RecoveryKind::Abandon;
        let source = &self.spec.executable;
        let control = self.lifecycle.as_ref().ok_or_else(mismatch)?;
        let offline = crate::StateGuard::acquire(&self.spec.paths)
            .map_err(|error| ServiceError::Busy(error.to_string()))?;
        let mut owner = required(layout)?;
        let marker = ownership::read_update(layout)?.ok_or_else(mismatch)?;
        let view = self.inspect_recovery(layout, &owner).await?;
        let retry_delay = view.state == ManagerState::Restarting;
        preflight(&self.spec.paths)?;
        let journal = journal_identity(layout)?;
        let applied = SettingsStore::open(&layout.identity.config)
            .and_then(|store| store.load_applied(&layout.identity.state))
            .map_err(setup::settings_error)?
            .ok_or_else(mismatch)?;
        let document = if repair {
            None
        } else {
            crate::lifecycle::receipt_document(&self.spec.paths)
                .map_err(|error| ServiceError::Lifecycle(error.to_string()))?
        };
        let receipt = document.as_ref().map(|(_, text)| text);
        let path = archive_path(layout, approval);
        let archive = match ownership::read_private(&path, ownership::MAX_MANIFEST_BYTES) {
            Ok(bytes) => serde_json::from_slice::<Archive>(&bytes)?,
            Err(ServiceError::Io(e)) if e.kind() == io::ErrorKind::NotFound => Archive {
                kind: recovery.kind,
                ordinary: if recovery.kind == RecoveryKind::Rollback {
                    Some(Ordinary {
                        approval: recovery.prior,
                        launcher: launcher.into(),
                        directory: parent_identity(launcher)?,
                    })
                } else {
                    None
                },
                approval,
                sha256: digest.into(),
                source: source.clone(),
                update: marker.clone(),
                owner: owner.clone(),
                closed: matches!(claim.state, DrainState::Closed(_)),
                entry: entry(&fs::symlink_metadata(launcher)?),
                applied: applied.clone(),
                journal,
                receipt: receipt.cloned(),
                // The observed state is transient. Bind authority to the
                // exact previous registration even when it is now stopped.
                retry_delay: false,
                pause_sha256: Some(retry::paused(&owner.current, approval).digest),
            },
            Err(error) => return Err(error),
        };
        let old = &archive.update;
        old.validate(self, layout)?;
        if archive.kind != recovery.kind
            || archive.approval != approval
            || approval == recovery.prior
            || archive.sha256 != digest
            || archive.source != *source
            || archive.applied != applied
            || archive.journal != journal
            || archive.receipt.as_ref() != receipt
            || !old.before.current.enabled
            || old.before.current.inhibited
            || !Self::matches_registration(self.spec.platform, layout, &old.before.current)?
        {
            return Err(mismatch());
        }
        let predecessor = generation_digest(&old.before.current.executable).ok_or_else(mismatch)?;
        if ownership::verify_staged_executable(layout, predecessor)?
            != old.before.current.executable
        {
            return Err(mismatch());
        }
        let previous_claim = if recovery.kind == RecoveryKind::Rollback {
            let ordinary = archive.ordinary.as_ref().ok_or_else(mismatch)?;
            let failed = generation_digest(&old.candidate.executable).ok_or_else(mismatch)?;
            let daemon = &applied.daemon;
            if ordinary.approval != recovery.prior
                || ordinary.launcher != launcher
                || ordinary.directory != parent_identity(launcher)?
                || failed != recovery.proof
                || digest == failed
                || digest == predecessor
                || applied.has_overrides
                || applied.captured.as_ref() != Some(&policy(layout)?)
                || daemon.service_id.as_deref() != Some(layout.identity.service_id.as_str())
                || daemon.state_dir != layout.identity.state
                || daemon.config_dir != layout.identity.config
                || (daemon.executable != old.before.current.executable
                    && daemon.executable != old.candidate.executable)
            {
                return Err(mismatch());
            }
            verify_candidate(layout, old)?;
            claim.matches_approval(recovery.prior, failed)
                && matches!(claim.state, DrainState::Ordinary)
        } else {
            let prior = archive.prior()?;
            let original = prior.decision(old)?;
            if old.restart
                || Some(approval) == prior.stamp
                || prior.approval != recovery.prior
                || prior.install_path != launcher
                || ownership::hash(original.as_bytes()) != recovery.proof
            {
                return Err(mismatch());
            }
            // Only an offline abandonment of a pre-commit stop can
            // supersede an edited policy. The old decision and applied
            // history still have to match. The replacement proof binds
            // the saved document and can only leave the owner inhibited.
            if recovery.kind == RecoveryKind::Abandon
                && archive.owner.pending.as_deref() == Some("stopping")
                && !archive.owner.current.inhibited
                && policy(layout)?.revision > prior.settings.revision
            {
                prior.verify_artifacts(layout, old)?;
            } else {
                prior.verify(layout, old)?;
            }
            archive.check_history(layout)?;
            ownership::verify_recovery_cli(&prior.source, &prior.sha256)?;
            claim.matches_approval(prior.approval, &prior.sha256)
                && match &claim.state {
                    DrainState::Pending(recorded) => !archive.closed && *recorded == original,
                    DrainState::Closed(active) => archive.closed && *active == prior.sha256,
                    DrainState::Fresh(_) | DrainState::Ordinary => false,
                }
        };
        let next = archive.replacement(self, layout)?;
        let Phase::Drain(mut drain) = next.phase.clone() else {
            return Err(mismatch());
        };
        let decision = drain.decision(&next)?;
        let proof = ownership::hash(decision.as_bytes());
        if expected.is_some_and(|expected| expected != proof) {
            return Err(mismatch());
        }
        let mut inhibited = next.before.clone();
        inhibited.current.inhibited = true;
        let original_marker = marker == *old;
        let mut published = next.clone();
        published.phase = Phase::Drain(Box::new(Drain {
            step: Step::Published,
            ..(*drain).clone()
        }));
        let transferred = claim.matches_approval(approval, digest)
            && matches!(&claim.state, DrainState::Pending(recorded) if *recorded == decision);
        let retired = !repair
            && owner == inhibited
            && marker == next
            && claim.matches_approval(approval, predecessor)
            && matches!(&claim.state, DrainState::Closed(active) if active == predecessor);
        if (!previous_claim && !transferred && !retired)
            || (previous_claim && !original_marker)
            || (original_marker && owner != archive.owner)
            || (!original_marker && marker != next && !(repair && marker == published))
        {
            return Err(mismatch());
        }
        // Once the replacement registration is being installed the manager
        // may legitimately need a reload. Only the exact staged owner may
        // enter that interval. Publication rechecks both registration files.
        let new_owner = next.is_candidate(&owner)?;
        // Previous stopped-only proofs never acquire permission. A legacy
        // retry approval remains limited to its original archived owner.
        let may_pause =
            drain.pause_sha256.is_some() || (archive.retry_delay && owner == archive.owner);
        if retry_delay && !may_pause {
            return Err(mismatch());
        }
        if new_owner {
            if !repair
                || owner.current != next.candidate
                || !matches!(owner.pending.as_deref(), None | Some("installing"))
                || owner.operation_before.is_some()
                || owner.shutdown_ticket.is_some()
            {
                return Err(mismatch());
            }
            if owner.pending.is_some() && transferred && marker == next {
                let unit = retry::file(layout, &next, &drain)?;
                if unit == retry::Unit::Paused && !may_pause {
                    return Err(mismatch());
                }
            } else {
                ownership::check_registration(layout, &owner)?;
                view.check_policy(&owner, false)?;
            }
        } else {
            if owner != archive.owner && owner != inhibited {
                return Err(mismatch());
            }
            if may_pause && transferred && marker == next {
                if retry::file(layout, &next, &drain)? == retry::Unit::Candidate {
                    return Err(mismatch());
                }
            } else {
                ownership::check_registration(layout, &owner)?;
                view.check_policy(&owner, false)?;
            }
        }
        let switched = drain.published(&next.candidate.executable)?;
        if switched {
            if !repair || !new_owner || owner.pending.is_some() {
                return Err(mismatch());
            }
        } else if marker == published
            || entry(&verify_original(layout, &next.before.current, launcher)?) != archive.entry
            || (recovery.kind == RecoveryKind::Repair
                && !archive.prior()?.published(&old.candidate.executable)?)
        {
            return Err(mismatch());
        }
        if let Some(ticket) = &archive.owner.shutdown_ticket {
            // Older daemons persist intermediate phases at the same pathname.
            // Bind the entire file, even when it holds an unrelated old ticket.
            // Only the exact stopped operation resolves the pending shutdown.
            let matching = document
                .as_ref()
                .map(|(record, _)| record)
                .filter(|record| record.operation.ticket == *ticket);
            if matching.map(|record| &record.operation) != control.receipt(ticket).await?.as_ref()
                || matching.is_some_and(|record| {
                    record.identity != applied.daemon
                        || record.operation.phase == ShutdownPhase::Stopped
                })
            {
                return Err(mismatch());
            }
        }
        let respond = |status| DrainResponse {
            drain_proof: proof.clone(),
            recovery_proof: Some(proof.clone()),
            pause_sha256: drain.pause_sha256.clone(),
            prior_stamp: Some(recovery.prior),
            settings_before: drain.settings.clone(),
            settings_target: drain.settings.clone(),
            unpin_context: None,
            candidate_sha256: digest.into(),
            launcher_directory: drain.directory,
            launcher_entry: drain.entry,
            status,
        };
        if expected.is_none() {
            if !previous_claim {
                return Err(mismatch());
            }
            let observed = self.inspect_recovery(layout, &owner).await?;
            observed.check_policy(&owner, false)?;
            ownership::check_registration(layout, &owner)?;
            if observed.state == ManagerState::Restarting && !may_pause {
                return Err(mismatch());
            }
            return Ok(respond(Self::observed_status(
                layout,
                &owner,
                observed,
                Some(owner.current.executable.clone()),
                None,
            )));
        }

        if previous_claim {
            let current = self.inspect_recovery(layout, &owner).await?;
            current.check_policy(&owner, false)?;
            ownership::check_registration(layout, &owner)?;
            if current.state == ManagerState::Restarting && !may_pause {
                return Err(mismatch());
            }
            if ownership::stage_executable_with_digest(layout, source, Some(digest))?
                != next.candidate.executable
            {
                return Err(mismatch());
            }
            ownership::archive_recovery(&path, &serde_json::to_vec(&archive)?)?;
        }
        drain.verify(layout, &next)?;
        if previous_claim {
            claim
                .replace_drain(approval, digest, decision)
                .map_err(queue_error)?;
        }
        #[cfg(test)]
        interrupt(1)?;
        if original_marker {
            // A visible reservation may be a retry after a failed directory
            // sync. Persist that entry before advancing the service marker.
            File::open(&layout.identity.config)?.sync_all()?;
            ownership::save_update(layout, &next)?;
        }
        #[cfg(test)]
        interrupt(2)?;
        if !new_owner {
            File::open(&layout.directory)?.sync_all()?;
            if may_pause && !retired {
                self.settle_restarts(layout, &owner, &next, &drain).await?;
            }
            self.require_settled(layout, &owner).await?;
            ownership::check_registration(layout, &owner)?;
            if required(layout)? != owner {
                return Err(mismatch());
            }
            if owner == archive.owner {
                owner = inhibited;
                ownership::save(layout, &owner)?;
            }
        }
        #[cfg(test)]
        interrupt(3)?;
        if !repair {
            let status = self.status_from(layout, &owner).await?;
            if status.manager_state != ManagerState::Stopped
                || !status.enabled
                || !status.inhibited
                || status.daemon.is_some()
                || status.pending.is_some()
                || required(layout)? != owner
            {
                return Err(mismatch());
            }
            drain.verify(layout, &next)?;
            if !retired {
                claim.close(predecessor).map_err(queue_error)?;
            }
            #[cfg(test)]
            interrupt(4)?;
            File::open(&layout.identity.config)?.sync_all()?;
            ownership::remove_update(layout)?;
            return Ok(respond(status));
        }

        // Reuse the inhibited publisher. The durable marker stays Recovering
        // until registration, launcher and their directory barriers succeed.
        drain.step = Step::Install;
        let mut status = self
            .publish_drained(
                layout,
                &mut owner,
                &next,
                &drain,
                Publication::Repair(offline),
                publish,
            )
            .await?;
        ownership::save_update(layout, &published)?;
        status.pending = Some("awaiting_activation".into());
        Ok(respond(status))
    }
}
