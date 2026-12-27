//! Restore the legacy service only after Quip has drained and stopped.

use super::legacy::{LegacySnapshot, PORT};
use super::*;
use crate::settings::{ExecutionSettings, SettingsStore};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cutover {
    version: u32,
    service_id: String,
    phase: Phase,
    legacy: LegacySnapshot,
}

impl Cutover {
    pub(super) fn allows_capacity_change(&self) -> bool {
        self.version == 1 && self.phase != Phase::RollingBack
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Active,
    RollingBack,
    RolledBack,
}

#[derive(Serialize)]
pub struct MigrationRollbackReport {
    pub restored_previous_setup: bool,
    pub quip: ServiceStatus,
}

fn read(layout: &Layout) -> ServiceResult<Option<Cutover>> {
    let record = ownership::read_cutover(layout)?;
    if let Some(record) = &record
        && (record.version != 1 || record.service_id != layout.identity.service_id)
    {
        return Err(ServiceError::Ownership(
            "the takeover of your previous setup belongs to a different service".into(),
        ));
    }
    Ok(record)
}

pub(super) fn is_rolling_back(layout: &Layout) -> ServiceResult<bool> {
    Ok(read(layout)?.is_some_and(|cutover| cutover.phase == Phase::RollingBack))
}

pub(super) fn require_no_rollback(layout: &Layout) -> ServiceResult<()> {
    if is_rolling_back(layout)? {
        return Err(ServiceError::Degraded(
            "rerun quip migration rollback to finish restoring your previous setup".into(),
        ));
    }
    Ok(())
}

impl ServiceManager {
    pub(super) async fn verify_cutover(&self, layout: &Layout) -> ServiceResult<()> {
        self.check_active_cutover(layout, None).await.map(|_| ())
    }

    pub(super) async fn verify_cutover_start(&self, layout: &Layout) -> ServiceResult<()> {
        self.verify_cutover(layout).await?;
        if was_rolled_back(layout)? && saved_legacy_port(layout)? {
            return Err(ServiceError::Invalid(
                "your previous setup has been restored. Run quip setup to configure a separate port, or use --cutover to take over the legacy service again".into(),
            ));
        }
        Ok(())
    }

    /// An explicit repeat from the same source must keep the original rollback
    /// obligation. The legacy job is already parked at this point.
    pub(super) async fn check_active_cutover(
        &self,
        layout: &Layout,
        source: Option<&Path>,
    ) -> ServiceResult<bool> {
        let Some(cutover) = read(layout)? else {
            return Ok(false);
        };
        match cutover.phase {
            Phase::RollingBack => Err(ServiceError::Degraded(
                "rerun quip migration rollback to finish restoring your previous setup".into(),
            )),
            Phase::RolledBack => Ok(false),
            Phase::Active => {
                if let Some(source) = source
                    && !cutover.legacy.is_same_source(source)?
                {
                    return Err(ServiceError::Invalid(
                        "roll back the current takeover of your previous setup before selecting another source"
                            .into(),
                    ));
                }
                self.verify_legacy_parked(layout, &cutover.legacy).await?;
                Ok(true)
            }
        }
    }

    pub(super) async fn commit_cutover(
        &self,
        layout: &Layout,
        legacy: &LegacySnapshot,
    ) -> ServiceResult<()> {
        self.verify_legacy_parked(layout, legacy).await?;
        if let Some(current) = read(layout)?
            && current.phase != Phase::RolledBack
            && (current.phase != Phase::Active || &current.legacy != legacy)
        {
            return Err(ServiceError::Ownership(
                "a different takeover of your previous setup is already recorded".into(),
            ));
        }
        ownership::save_cutover(
            layout,
            &Cutover {
                version: 1,
                service_id: layout.identity.service_id.clone(),
                phase: Phase::Active,
                legacy: legacy.clone(),
            },
        )
    }

    pub(super) async fn restore_setup_legacy(
        &self,
        layout: &Layout,
        legacy: &LegacySnapshot,
    ) -> ServiceResult<()> {
        let published = match read(layout)? {
            Some(current) if current.phase == Phase::Active && &current.legacy == legacy => true,
            Some(current) if current.phase != Phase::RolledBack => {
                return Err(ServiceError::Ownership(
                    "setup recovery found a different takeover of your previous setup".into(),
                ));
            }
            _ => false,
        };
        self.restore_legacy(layout, legacy).await?;
        if published {
            ownership::remove_cutover(layout)?;
        }
        Ok(())
    }

    /// Restore the recorded service of the earlier install. Keep Quip's journal, settings, and
    /// executable registrations available and inhibit its daemon.
    pub async fn rollback_legacy_cutover(&self) -> ServiceResult<MigrationRollbackReport> {
        let layout = ownership::paths(&self.spec, false)?;
        let _lock = ownership::lock(&layout)?;
        update::require_no_update(&layout)?;
        setup::require_no_setup(&layout)?;
        chat_import::require_no_chat_import(&layout)?;
        let mut cutover = read(&layout)?.ok_or_else(|| {
            ServiceError::Invalid(
                "no takeover of your previous setup's service was recorded".into(),
            )
        })?;
        if cutover.phase != Phase::RolledBack {
            let _source_lock = cutover.legacy.lock(&layout)?;
            let mut manifest = required(&layout)?;
            let before = manifest.clone();
            let starting = cutover.phase == Phase::Active;
            if starting {
                self.verify_legacy_parked(&layout, &cutover.legacy).await?;
                cutover.phase = Phase::RollingBack;
                ownership::save_cutover(&layout, &cutover)?;
            }
            if let Err(error) = self.stop_with_transition_wait(&layout, &mut manifest).await {
                if starting && matches!(error, ServiceError::Busy(_)) && manifest == before {
                    cutover.phase = Phase::Active;
                    ownership::save_cutover(&layout, &cutover)?;
                }
                return Err(error);
            }
            self.restore_legacy(&layout, &cutover.legacy).await?;
            cutover.phase = Phase::RolledBack;
            ownership::save_cutover(&layout, &cutover)?;
        }
        Ok(MigrationRollbackReport {
            restored_previous_setup: true,
            quip: self.status().await?,
        })
    }
}

pub(super) fn was_rolled_back(layout: &Layout) -> ServiceResult<bool> {
    Ok(read(layout)?.is_some_and(|cutover| cutover.phase == Phase::RolledBack))
}

fn saved_legacy_port(layout: &Layout) -> ServiceResult<bool> {
    let store =
        SettingsStore::open(&layout.identity.config).map_err(super::setup::settings_error)?;
    let snapshot = match store.load() {
        Ok(snapshot) => snapshot,
        Err(crate::settings::SettingsError::Missing) => return Ok(false),
        Err(error) => return Err(super::setup::settings_error(error)),
    };
    Ok(matches!(
        snapshot.settings.execution,
        ExecutionSettings::ManagedOmlx(settings) if settings.port == Some(PORT)
    ))
}
