//! The plans the daemon can switch between without measuring again.
//! A listing is advisory. The controller repeats the checks at the
//! drain and against the launch, before committing a settings edit.

use super::{
    CapacityReceipt, CapacityTarget, ReceiptLookup,
    elastic::{
        CapacityPlanSettings,
        rows_check::{Rows, verified_rows},
    },
    host::HostFacts,
};
use crate::{
    RuntimeError, RuntimePaths, SettingsSnapshot, SettingsStamp, SettingsStore,
    settings::{ExecutionSettings, ManagedOmlxSettings, Settings, SettingsError, SettingsResult},
};

#[derive(Debug, PartialEq, Eq)]
pub struct MacPlans {
    pub stamp: SettingsStamp,
    pub model: String,
    /// The saved choice, even if the measurement is now stale.
    pub saved: Option<(u8, u64)>,
    /// The automatic limit in tokens.
    pub automatic: u64,
    /// Verified simultaneous requests and tokens per request.
    pub fixed: Option<(u8, u64)>,
}

pub fn mac_plans(paths: &RuntimePaths) -> crate::Result<MacPlans> {
    let snapshot = SettingsStore::open(&paths.config)
        .and_then(|store| store.load())
        .map_err(state)?;
    let model = &managed(&snapshot.settings).map_err(state)?.model;
    let others = crate::engine::omlx::installed_models(&snapshot.settings, &paths.config, model);
    let (plans, _) = available(
        &snapshot,
        &paths.state,
        &HostFacts::detect(),
        !others.is_empty(),
    )?;
    Ok(plans)
}

fn state(error: impl std::fmt::Display) -> RuntimeError {
    RuntimeError::State(error.to_string())
}

fn managed(settings: &Settings) -> SettingsResult<&ManagedOmlxSettings> {
    let ExecutionSettings::ManagedOmlx(mac) = &settings.execution else {
        return Err(SettingsError::Invalid("this change requires managed oMLX"));
    };
    if mac.instances.is_some() || mac.context_tokens.is_some() || mac.qwen4_ple_ssd_offload {
        return Err(SettingsError::Invalid(
            "review the existing execution pins first",
        ));
    }
    Ok(mac)
}

pub(crate) fn available(
    snapshot: &SettingsSnapshot,
    state_dir: &std::path::Path,
    facts: &HostFacts,
    other_models: bool,
) -> crate::Result<(MacPlans, CapacityReceipt)> {
    let settings = &snapshot.settings;
    let mac = managed(settings).map_err(state)?;
    if facts.mac().is_none_or(|mac| mac.translated)
        || facts.os != "macos"
        || facts.arch != "aarch64"
    {
        return Err(state("capacity plans require native Apple Silicon"));
    }
    if other_models {
        return Err(state(
            "another installed model shares the server-wide scheduler",
        ));
    }
    let target = CapacityTarget::omlx(mac, facts)
        .ok_or_else(|| state("could not identify the configured Mac model"))?;
    let ReceiptLookup::Matched(base) = target.lookup(state_dir) else {
        return Err(state("run quip probe on this Mac before changing plans"));
    };
    if base.profile.instances != 1 || base.profile.ple_ssd_offload {
        return Err(state(
            "a plan change requires a measurement for one resident model copy",
        ));
    }
    let pair = |rows: Rows| (rows.count, rows.window);
    let plans = MacPlans {
        stamp: snapshot.stamp.clone(),
        model: mac.model.clone(),
        saved: settings
            .capacity
            .plan
            .as_ref()
            .map(|pin| pin.validate_rows(&settings.execution))
            .transpose()
            .map_err(state)?
            .map(pair),
        automatic: target
            .resolve_lookup(ReceiptLookup::Matched(base.clone()))
            .limit,
        fixed: verified_rows(state_dir, &base).map(pair),
    };
    Ok((plans, base))
}

pub(crate) fn edit(source: &Settings, rows: Option<Rows>) -> SettingsResult<Settings> {
    managed(source)?;
    let mut next = source.clone();
    next.capacity.plan = if let Some(rows) = rows {
        let mut proposed = CapacityPlanSettings::rows(rows.count, rows.window);
        if let Some(current) = &source.capacity.plan {
            current
                .validate_rows(&source.execution)
                .map_err(SettingsError::Invalid)?;
            proposed.copies[0].memory = current.copies[0].memory;
        }
        Some(proposed)
    } else {
        None
    };
    next.validate()?;
    if next == *source {
        return Err(SettingsError::Invalid("the saved plan is unchanged"));
    }
    Ok(next)
}
