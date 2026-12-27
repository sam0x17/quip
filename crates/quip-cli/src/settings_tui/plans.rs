//! Switch a local Mac's plan through the daemon. The picker never writes
//! settings or invokes the ordinary save, restart or probe fallback paths.

use super::{EditSession, connect, display_profile};
use crate::capacity_view::phase_label;
use quip_runtime::{
    Client, ExecutionSettings, RuntimeError, RuntimePaths,
    capacity::{MacPlans, grouped, mac_plans},
};
use quip_tui::settings::{Applied, MeasuredPlans, ReadPlans, SaveControl};
use quip_types::{
    CapacityCommand, CapacityPhase, CapacityRun, CapacityStart, ClientAction, EngineBackend,
    ErrorCode, ServerResult,
};
use std::{sync::Arc, time::Duration};
use tokio::time::{sleep, timeout};

#[cfg(test)]
mod tests;

const STALE: &str = "The settings or measurements changed. Reopen /settings to review them.";
const UNKNOWN: &str = "Quip could not confirm the capacity plan change. Check `quip probe --status` and `quip capacity plans` before retrying.";

pub(super) fn reader(session: Arc<EditSession>) -> Option<Arc<ReadPlans>> {
    if session.paths.is_remote()
        || !cfg!(all(target_os = "macos", target_arch = "aarch64"))
        || !matches!(
            session.baseline().1.execution,
            ExecutionSettings::ManagedOmlx(_)
        )
    {
        return None;
    }
    Some(Arc::new(move || {
        let session = Arc::clone(&session);
        Box::pin(async move {
            let plans = read(&session).await?;
            Ok(MeasuredPlans {
                model: plans.model.clone(),
                saved: plans.saved,
                automatic: plans.automatic,
                fixed: plans.fixed,
                switch: Box::new(move |rows, control| {
                    Box::pin(async move {
                        let fresh = read(&session).await?;
                        if fresh != plans {
                            return Err(STALE.into());
                        }
                        change(&session.paths, plans, rows, &control).await
                    })
                }),
            })
        })
    }))
}

async fn read(session: &EditSession) -> Result<MacPlans, String> {
    let paths = session.paths.clone();
    let plans = tokio::task::spawn_blocking(move || mac_plans(&paths))
        .await
        .map_err(|_| "Reading the Mac capacity measurements stopped.".to_owned())?
        .map_err(|error| format!("Cannot switch plans. {error}"))?;
    if session.baseline().0.as_ref() != Some(&plans.stamp) {
        return Err(STALE.into());
    }
    Ok(plans)
}

/// Each exchange uses the original stream. Losing that connection cannot
/// transfer a pending operation to another daemon, even on the same socket.
async fn request(
    client: &mut Client,
    command: CapacityCommand,
    model: &str,
    accepted: Option<&str>,
) -> Result<CapacityRun, String> {
    let action = ClientAction::Capacity(Box::new(command));
    let reply = timeout(Duration::from_secs(10), client.request(action)).await;
    match reply {
        Ok(Ok(ServerResult::Capacity(status)))
            if status.backend == EngineBackend::Omlx
                && status.probe_model.as_deref() == Some(model) =>
        {
            if let Some(run) = status.run
                && !run.automatic
                && run.phase != CapacityPhase::Unknown
                && !run.run_id.trim().is_empty()
                && accepted.map_or_else(|| !run.phase.is_finished(), |id| id == run.run_id)
            {
                return Ok(run);
            }
        }
        Ok(Err(RuntimeError::Remote(error))) if accepted.is_none() => {
            let hint = if error.code == ErrorCode::InvalidRequest {
                "Check that both Quip and its daemon are up to date."
            } else {
                "Reopen /settings to review the plan."
            };
            return Err(format!(
                "The daemon refused the plan change. {} {hint}",
                error.message
            ));
        }
        _ => {}
    }
    Err(UNKNOWN.into())
}

async fn change(
    paths: &RuntimePaths,
    plans: MacPlans,
    rows: Option<(u8, u64)>,
    control: &SaveControl,
) -> Result<Applied, String> {
    if paths.is_remote() || rows == plans.saved || (rows.is_some() && rows != plans.fixed) {
        return Err(STALE.into());
    }
    let (mut client, _) = connect(paths)
        .await
        .map_err(|_| "Plan unchanged. Check the local Quip service and try again.".to_owned())?;
    let start = CapacityCommand::ApplyPlan {
        revision: plans.stamp.revision,
        digest: plans.stamp.digest,
        model: plans.model.clone(),
        rows,
        start: CapacityStart::TurnBoundary,
        wait_seconds: None,
    };
    control.begin_apply()?;
    let mut run = request(&mut client, start, &plans.model, None).await?;
    let mut cancelling = false;
    while !run.phase.is_finished() {
        control.plan_progress(phase_label(run.phase));
        let command = tokio::select! {
            biased;
            () = control.cancellation().cancelled(), if !cancelling => {
                cancelling = true;
                CapacityCommand::CancelRun {
                    model: plans.model.clone(),
                    run_id: run.run_id.clone(),
                }
            }
            () = sleep(Duration::from_secs(1)) => CapacityCommand::Status,
        };
        run = request(&mut client, command, &plans.model, Some(&run.run_id)).await?;
    }
    if run.phase != CapacityPhase::Applied {
        return Err(format!(
            "Plan change {}. {}",
            phase_label(run.phase),
            run.detail
                .as_deref()
                .unwrap_or("Check `quip probe --status`.")
        ));
    }
    let label = match rows {
        Some((count, window)) => format!(
            "{count} concurrent requests at {} tokens each",
            grouped(window)
        ),
        None => format!("Automatic ({} tokens)", grouped(plans.automatic)),
    };
    Ok(Applied {
        message: if run.applies_at_next_start {
            format!("Saved {label}. It applies at the next `quip engine start`.")
        } else {
            format!("Applied {label}.")
        },
        profile: display_profile(&mut client).await,
        retry: None,
    })
}
