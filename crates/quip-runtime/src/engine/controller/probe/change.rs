//! A measured plan change uses the probe's drain, stop, cancellation and
//! restoration path. Its tentative settings exist only in the candidate
//! launch. The settings rename is the decision, so a crash cannot strand
//! an unverified pin or a rollback document in the next daemon's path.

use super::{
    EngineController, EnginePlan, PLAN_CHANGED, ProbeCheck, ProbeHandle, ProbeTransition, RunKind,
    SavedPlan,
};
use crate::{
    RuntimeError, RuntimePaths, SettingsStamp, SettingsStore,
    capacity::{
        AppliedCapacity, CapacityReceipt, elastic::rows_check::Rows, mac_plans, probe::ProbeCancel,
    },
    engine::{EngineIntent, omlx::ManagedOmlxPlan, read_engine_intent},
    execution::protocol,
    settings::{SettingsActivation, SetupSettings},
};
use quip_types::{CapacityStart, ErrorCode, ProtocolError};

pub(super) struct Change {
    paths: RuntimePaths,
    stopped: bool,
    pub(super) cancel: ProbeCancel,
}

fn conflict() -> RuntimeError {
    RuntimeError::State(PLAN_CHANGED.into())
}

fn state(error: impl std::fmt::Display) -> RuntimeError {
    RuntimeError::State(error.to_string())
}

impl EngineController {
    pub(crate) async fn begin_plan_change(
        self,
        paths: &RuntimePaths,
        stamp: SettingsStamp,
        model: String,
        rows: Option<(u8, u64)>,
        start: CapacityStart,
        wait_seconds: Option<u64>,
    ) -> Result<(ProbeHandle, ProbeTransition), Box<(Self, ProtocolError)>> {
        let reviewed = (|| {
            let managed = self.managed.as_ref().ok_or_else(conflict)?;
            let EnginePlan::Omlx(mac) = managed.plan.as_ref() else {
                return Err(state("capacity plans require managed oMLX"));
            };
            if managed.process.is_some() == managed.inhibited
                || managed.routes.has_published_generation() == managed.inhibited
                || managed.routes.served_ids().iter().any(|id| id != &model)
                || managed.relaunch_pending.is_some()
            {
                return Err(conflict());
            }
            let rows = rows
                .map(|(count, window)| Rows::new(count, window))
                .transpose()
                .map_err(state)?;
            let change = Change {
                paths: paths.clone(),
                stopped: managed.inhibited,
                cancel: ProbeCancel::new(),
            };
            let _operation = change.operation()?;
            let lock = mac.lock_plan_settings().map_err(state)?;
            let (base, proposed) = change.review(mac, &stamp, &model, rows)?;
            lock.prepare_plan(&stamp, proposed).map_err(state)?;
            Ok(SavedPlan {
                model,
                stamp,
                rows,
                receipt: Some(Box::new(base)),
                change: Some(Box::new(change)),
            })
        })();
        let plan = match reviewed {
            Ok(plan) => plan,
            Err(error) => {
                return Err(Box::new((
                    self,
                    protocol(ErrorCode::Conflict, error.to_string()),
                )));
            }
        };
        self.begin_run(
            paths,
            RunKind::Change(start, wait_seconds),
            Some(ProbeCheck::Plan(plan)),
        )
        .await
    }
}

impl Change {
    pub(super) fn operation(&self) -> crate::Result<crate::service::CapacityChangeLock> {
        crate::service::lock_capacity_change(&self.paths.config).map_err(state)
    }

    fn review(
        &self,
        mac: &ManagedOmlxPlan,
        stamp: &SettingsStamp,
        model: &str,
        rows: Option<Rows>,
    ) -> crate::Result<(CapacityReceipt, crate::Settings)> {
        let intent = read_engine_intent(&self.paths.state)?;
        if self.stopped != (intent == EngineIntent::Inhibited) || self.cancel.is_cancelled() {
            return Err(conflict());
        }
        let snapshot = SettingsStore::open(&self.paths.config)
            .and_then(|store| store.load())
            .map_err(state)?;
        if snapshot.stamp != *stamp || mac.probe_model() != model {
            return Err(conflict());
        }
        let facts = mac
            .change_inventory(&snapshot.settings)
            .ok_or_else(conflict)?;
        let (plans, base) = mac_plans::available(&snapshot, &self.paths.state, &facts, false)?;
        if rows.is_some_and(|rows| Some((rows.count, rows.window)) != plans.fixed) {
            return Err(state("no matching measurement for these Mac rows"));
        }
        let proposed = mac_plans::edit(&snapshot.settings, rows).map_err(state)?;
        Ok((base, proposed))
    }

    pub(super) fn recheck(
        &self,
        mac: &ManagedOmlxPlan,
        plan: &SavedPlan,
    ) -> crate::Result<crate::Settings> {
        let (base, proposed) = self.review(mac, &plan.stamp, &plan.model, plan.rows)?;
        if plan.receipt.as_deref() != Some(&base) {
            return Err(conflict());
        }
        Ok(proposed)
    }

    pub(super) fn prepare(
        &self,
        mac: &ManagedOmlxPlan,
        plan: &SavedPlan,
        lock: &SettingsActivation,
        actual: &AppliedCapacity,
        preview: bool,
    ) -> crate::Result<Decision> {
        let proposed = self.recheck(mac, plan)?;
        let base = plan.receipt.as_deref().ok_or_else(conflict)?;
        if preview != self.stopped
            || actual.backend != base.profile.backend
            || actual.instances != 1
            || actual.worker.is_some()
            || !actual.gpus.is_empty()
            || !actual.models.is_empty()
            || actual.automatic != plan.rows.is_none()
            || actual.context_tokens != plan.rows.map_or(base.context_tokens, |rows| rows.window)
        {
            return Err(conflict());
        }
        let edit = lock.prepare_plan(&plan.stamp, proposed).map_err(state)?;
        Ok(Decision {
            edit,
            cancel: self.cancel.clone(),
        })
    }
}

pub(super) struct Decision {
    edit: SetupSettings,
    cancel: ProbeCancel,
}

impl Decision {
    pub(super) fn commit(&self, settings: &SettingsActivation) -> crate::Result<()> {
        // Serialize the final cancellation check with the settings rename.
        // No worker awaits or engine operations inside this short section.
        self.cancel
            .while_active(|| {
                if let Err(error) = settings.apply(&self.edit) {
                    // A directory sync error may follow a successful rename.
                    // Only restore our own exact bytes. Never replace a later edit.
                    if matches!(error, crate::SettingsError::Io(_))
                        && settings.applied(&self.edit).map_err(state)?
                    {
                        settings.restore(&self.edit).map_err(state)?;
                    }
                    return Err(state(error));
                }
                Ok(())
            })
            .ok_or_else(conflict)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{ExecutionSettings, ManagedOmlxSettings};
    use quip_types::fault::{Action, Errno, FaultPlan};

    fn fixture() -> (tempfile::TempDir, SettingsStore, crate::SettingsSnapshot) {
        let home = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(home.path().join("config")).unwrap();
        let settings = crate::Settings {
            execution: ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new(
                "/fixture/python".into(),
            )),
            ..Default::default()
        };
        let initial = store.initialize(settings).unwrap();
        let snapshot = store
            .update_document(
                &initial.stamp,
                &format!("# Operator note.\n{}", initial.toml),
            )
            .unwrap();
        (home, store, snapshot)
    }

    fn prepare(lock: &SettingsActivation, original: &crate::SettingsSnapshot) -> Decision {
        let requested =
            mac_plans::edit(&original.settings, Some(Rows::new(4, 131_072).unwrap())).unwrap();
        Decision {
            edit: lock.prepare_plan(&original.stamp, requested).unwrap(),
            cancel: ProbeCancel::new(),
        }
    }

    #[test]
    fn the_decision_is_the_only_settings_write_and_cancellation_wins_before_it() {
        let (_home, store, original) = fixture();
        let lock = store.lock_activation().unwrap();
        let cancelled = prepare(&lock, &original);
        assert_eq!(store.load().unwrap().stamp, original.stamp);
        cancelled.cancel.cancel();
        assert!(cancelled.commit(&lock).is_err());
        assert_eq!(store.load().unwrap().toml, original.toml);
        let decision = prepare(&lock, &original);
        decision.commit(&lock).unwrap();
        decision.cancel.cancel();
        let applied = store.load().unwrap();
        assert_eq!(applied.stamp.revision, original.stamp.revision + 1);
        assert!(applied.toml.contains("# Operator note."));
        assert!(applied.settings.capacity.plan.is_some());
        assert_eq!(store.load().unwrap().stamp, applied.stamp);
    }

    #[test]
    fn a_failed_settings_rename_leaves_the_automatic_plan_selected() {
        for point in [
            "settings.write.before_rename",
            "settings.write.after_rename",
        ] {
            let (_home, store, original) = fixture();
            let lock = store.lock_activation().unwrap();
            let decision = prepare(&lock, &original);
            let fault = FaultPlan::new()
                .at(&format!("{point}/settings.toml"), Action::Error(Errno::Eio))
                .scoped(store.requested().canonicalize().unwrap())
                .install();
            assert!(decision.commit(&lock).is_err());
            // A failure after rename also visits the hook during restoration.
            let restored = point.ends_with("after_rename");
            assert_eq!(fault.hits(point), if restored { 2 } else { 1 });
            drop(fault);
            let final_file = store.load().unwrap();
            assert_eq!(
                final_file.stamp.revision,
                original.stamp.revision + if restored { 2 } else { 0 }
            );
            assert!(final_file.settings.capacity.plan.is_none());
            assert!(final_file.toml.contains("# Operator note."));
        }
    }

    #[test]
    fn decision_cannot_replace_a_later_edit() {
        let (_home, store, original) = fixture();
        let decision = prepare(&store.lock_activation().unwrap(), &original);
        let other = store
            .update_document(
                &original.stamp,
                &format!("# Later edit.\n{}", original.toml),
            )
            .unwrap();
        assert!(decision.commit(&store.lock_activation().unwrap()).is_err());
        assert_eq!(store.load().unwrap().toml, other.toml);
    }

    #[test]
    fn service_operations_exclude_capacity_changes() {
        let (_home, store, _) = fixture();
        let config = store.requested();
        let change = || crate::service::lock_capacity_change(config);
        let guard = change().unwrap();
        assert!(change().is_err());
        drop(guard);
        for pending in [
            "setup.json",
            "cutover.json",
            "update.json",
            "chat-import.json",
        ] {
            let record = config.join("service").join(pending);
            std::fs::write(&record, b"{}").unwrap();
            assert!(change().is_err());
            std::fs::remove_file(record).unwrap();
            assert!(change().is_ok());
        }
    }
}
