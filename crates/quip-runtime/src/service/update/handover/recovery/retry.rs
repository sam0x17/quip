//! Only the approved previous registration can be paused. The on-disk
//! owner may already identify the replacement after a reboot.
use super::*;

pub(in crate::service::update::handover) fn paused(
    original: &Registration,
    approval: CommandId,
) -> Registration {
    let mut unit = original.clone();
    unit.contents.push_str(&format!(
        "\n# Quip recovery {approval}\n[Unit]\nConditionPathExists=!/\n\n[Service]\nRestart=no\n"
    ));
    unit.digest = ownership::hash(unit.contents.as_bytes());
    unit
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::service::update::handover) enum Unit {
    Previous,
    Paused,
    Candidate,
}

pub(in crate::service::update::handover) fn file(
    layout: &Layout,
    update: &PendingUpdate,
    drain: &Drain,
) -> ServiceResult<Unit> {
    let original = &update.before.current;
    let actual = ownership::read_private(&layout.identity.registration, 128 * 1024)?;
    if actual == original.contents.as_bytes() {
        Ok(Unit::Previous)
    } else if actual == update.candidate.contents.as_bytes() {
        Ok(Unit::Candidate)
    } else if actual == paused(original, drain.approval).contents.as_bytes() {
        Ok(Unit::Paused)
    } else {
        Err(mismatch())
    }
}

impl ServiceManager {
    /// The caller holds all five installer locks, including exclusive state.
    /// Never signal a process or submit a stop job based on a PID snapshot.
    pub(in crate::service::update::handover) async fn settle_restarts(
        &self,
        layout: &Layout,
        owner: &Manifest,
        update: &PendingUpdate,
        drain: &Drain,
    ) -> ServiceResult<()> {
        let original = &update.before.current;
        let temporary = paused(original, drain.approval);
        let verify = || {
            if required(layout)? != *owner
                || ownership::read_update(layout)?.as_ref() != Some(update)
                || entry(&verify_original(layout, original, &drain.install_path)?) != drain.entry
            {
                return Err(mismatch());
            }
            let queue = UpdateQueue::open(&self.spec.paths)
                .map_err(queue_error)?
                .ok_or_else(mismatch)?;
            if !queue
                .drain_matches(
                    drain.approval,
                    &drain.sha256,
                    &drain.install_path,
                    &drain.decision(update)?,
                    None,
                )
                .map_err(queue_error)?
            {
                return Err(mismatch());
            }
            drain.verify(layout, update)
        };
        let unit = file(layout, update, drain)?;
        let view = self.inspect_recovery(layout, owner).await?;
        if unit == Unit::Candidate {
            return Err(mismatch());
        }
        if unit == Unit::Previous {
            if view.needs_reload {
                if !view.restart_paused || view.state != ManagerState::Stopped {
                    return Err(mismatch());
                }
            } else {
                view.check_policy(owner, false)?;
                if view.state == ManagerState::Stopped {
                    return verify();
                }
            }
        }
        if unit == Unit::Previous && view.state == ManagerState::Restarting {
            verify()?;
            let current = self.inspect_recovery(layout, owner).await?;
            current.check_policy(owner, false)?;
            if current.state != ManagerState::Restarting
                || file(layout, update, drain)? != Unit::Previous
            {
                return Err(mismatch());
            }
            ownership::activate_file(layout, &temporary, false)?;
        }
        if file(layout, update, drain)? == Unit::Paused {
            verify()?;
            self.inspect_recovery(layout, owner).await?;
            if file(layout, update, drain)? != Unit::Paused {
                return Err(mismatch());
            }
            self.reload_manager(layout).await?;
            // A reload alone proves neither completion nor timer cancellation.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            loop {
                let current = self.inspect_recovery(layout, owner).await?;
                current.check_policy(owner, true)?;
                if current.state == ManagerState::Stopped {
                    break;
                }
                #[cfg(test)]
                let timed_out = super::super::EXPIRE_RETRY.replace(false);
                #[cfg(not(test))]
                let timed_out = false;
                if timed_out || tokio::time::Instant::now() >= deadline {
                    return Err(ServiceError::Busy(
                        "systemd is still retrying. Preserve the approval and repeat the same command after the unit settles.".into()
                    ));
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            verify()?;
            let settled = self.inspect_recovery(layout, owner).await?;
            settled.check_policy(owner, true)?;
            if settled.state != ManagerState::Stopped
                || file(layout, update, drain)? != Unit::Paused
            {
                return Err(mismatch());
            }
            ownership::activate_file(layout, original, false)?;
        }
        // The owner can be a generation ahead of the file. Sync the original
        // registration even when a prior rename survived a lost reply.
        ownership::sync_registration(layout, &update.before)?;
        verify()?;
        if self.inspect_recovery(layout, owner).await?.state != ManagerState::Stopped
            || file(layout, update, drain)? != Unit::Previous
        {
            return Err(mismatch());
        }
        self.reload_manager(layout).await?;
        verify()?;
        self.require_settled(layout, owner).await?;
        if file(layout, update, drain)? != Unit::Previous {
            return Err(mismatch());
        }
        Ok(())
    }
}
