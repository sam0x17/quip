//! The doctor's `gpus` check: for managed llama.cpp on x86_64 Linux, every
//! GPU the NVIDIA driver lists, which ones the model uses, what each of them
//! holds of it and why each other one is not used, so the `capacity.gpus`
//! choice is always visible. It
//! reads the GPUs with `nvidia-smi`, which also refreshes the inventory
//! cache the terminal's receipt lookups read.

use super::{Report, Status};
use quip_runtime::{
    ExecutionSettings, RuntimePaths, SettingsStore,
    capacity::{
        HostFact, grouped,
        host::{DetectedGpus, Exclusion, GpuChoice, GpuSetFacts, HostFacts, NvidiaSmi},
        installed_holdings,
        plan::GpuHolding,
    },
};

/// Record the check when the saved settings run managed llama.cpp on
/// x86_64 Linux.
pub(super) async fn check(
    report: &mut Report,
    paths: &RuntimePaths,
    engine: Option<&quip_types::EngineStatus>,
) {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return;
    }
    let Some(settings) = SettingsStore::open(&paths.config)
        .ok()
        .and_then(|store| store.load().ok())
        .map(|snapshot| snapshot.settings)
    else {
        return;
    };
    let ExecutionSettings::ManagedLlamaCpp(managed) = &settings.execution else {
        return;
    };
    let (state, config, options, choice) = (
        paths.state.clone(),
        paths.config.clone(),
        managed.gpu_options(),
        settings.effective_gpus(),
    );
    let installed = settings.clone();
    let read = tokio::task::spawn_blocking(move || {
        let read = GpuSetFacts::detect(
            &state,
            &HostFacts::detect(),
            &NvidiaSmi::system(),
            options,
            &choice,
        )
        .map_err(|error| error.to_string())?;
        // The saved settings give the one-slot split. Shared workers
        // can move layers to accommodate additional requests.
        let holdings = installed_holdings(&installed, &config, &read.facts());
        Ok((read, holdings))
    })
    .await
    .unwrap_or_else(|error| Err(error.to_string()));
    let (read, holdings) = match read {
        Ok((read, holdings)) => (Ok(read), holdings),
        Err(error) => (Err(error), None),
    };
    let (mut status, mut detail) = describe(read, &settings.capacity.gpus, holdings.as_deref());
    if managed.os_reserve_percent > 0 {
        detail.push_str(&format!(
            " Quip reserves {}% of each selected GPU’s VRAM for the OS and other apps.",
            managed.os_reserve_percent
        ));
    }
    if let Some(engine) = engine
        && (engine.next_gpus.is_some() || engine.gpu_switch_error.is_some())
        && let Some(line) = crate::capacity_view::engine_gpus(engine)
    {
        detail = format!("Saved GPU choice. {detail} {line}");
        if engine.gpu_switch_error.is_some()
            || engine
                .next_gpus
                .as_ref()
                .is_some_and(|next| next.blocked.is_some())
        {
            status = Status::Notice;
        }
    }
    report.record("gpus", status, detail);
}

/// The check for the inventory `read` and the saved `choice`: a header that
/// says how many GPUs are listed and which the model uses, or how many it
/// is split across, then each listed GPU in the driver's order with its
/// CUDA index and part of the model, and each chosen GPU it does not list. It is a
/// notice when a listed GPU cannot run the model, a chosen GPU is missing,
/// no GPU can be used, or the GPUs cannot be listed. `holdings`, what each
/// used GPU holds in CUDA order, name each GPU's layers of a split; without
/// them a split names only the projector and the output layer.
pub(super) fn describe(
    read: Result<DetectedGpus, String>,
    choice: &GpuChoice,
    holdings: Option<&[GpuHolding]>,
) -> (Status, String) {
    let inventory = match read {
        Ok(inventory) => inventory,
        Err(error) => return (Status::Notice, format!("Could not list the GPUs: {error}.")),
    };
    let selection = &inventory.selection;
    let index_of = |uuid: &str| {
        inventory
            .details
            .iter()
            .flatten()
            .find(|row| row.uuid == uuid)
            .and_then(|row| row.index)
    };
    let chosen = match choice {
        GpuChoice::All | GpuChoice::AllCapped(_) => "capacity.gpus = all".to_owned(),
        GpuChoice::Listed(uuids) => format!("capacity.gpus lists {}", uuids.len()),
        GpuChoice::Budgets(limits) => format!("capacity.gpus sets {} VRAM limits", limits.len()),
    };
    // Describe the saved selection above and the limits used for planning
    // below. A global reserve never rewrites per-card settings.
    let choice = &inventory.choice;
    let listed = match selection.listed {
        0 => "The NVIDIA driver lists no GPU".to_owned(),
        1 => "1 GPU listed".to_owned(),
        count => format!("{count} GPUs listed"),
    };
    let used = selection.launched();
    let mut detail = match used.first() {
        Some(_) if used.len() > 1 => {
            let across = match (used.len(), selection.listed) {
                (2, 2) => "both".to_owned(),
                (count, listed) if count == listed => format!("all {count}"),
                (count, _) => count.to_string(),
            };
            if holdings.is_some_and(|cards| cards.len() == used.len()) {
                format!("{listed}. Estimated split across {across} for one request ({chosen}).")
            } else {
                format!("{listed}; the model is split across {across} ({chosen}).")
            }
        }
        Some(gpu) => format!(
            "{listed}; the model uses {}{} ({chosen}).",
            HostFact::gpu_short_label(index_of(&gpu.device.uuid), &gpu.device.uuid),
            if !choice.is_all() && selection.listed > 1 {
                " only"
            } else {
                ""
            }
        ),
        None if selection.listed == 0 => format!("{listed} ({chosen})."),
        None => format!("{listed}; the model can use none of them ({chosen})."),
    };
    let mut notice = selection.used.is_empty() || !selection.missing.is_empty();
    for device in &inventory.devices {
        let label = HostFact::gpu_label(index_of(&device.uuid), &device.uuid);
        let mut memory = device.memory_total_mib.map_or_else(
            || "memory unknown".to_owned(),
            |mib| format!("{} MiB", grouped(mib)),
        );
        if matches!(choice, GpuChoice::Budgets(_) | GpuChoice::AllCapped(_)) {
            let percent = choice.percent(&device.uuid);
            memory.push_str(&format!(", VRAM limit {percent}%"));
            if let Some(total) = device.memory_total_mib {
                let cap = total as f64 * f64::from(percent) / 102_400.0;
                memory.push_str(&format!(" ({cap:.1} GiB)"));
            }
        }
        let role = match used.iter().position(|gpu| gpu.device.uuid == device.uuid) {
            Some(index) => {
                let display = used[index]
                    .details
                    .as_ref()
                    .is_some_and(|details| details.display_active == Some(true));
                let holding = holdings
                    .filter(|holdings| holdings.len() == used.len())
                    .and_then(|holdings| holdings.get(index));
                let holds = match (index, used.len()) {
                    _ if holding.is_some() => format!(
                        "CUDA{index}, {}",
                        holding.map(GpuHolding::text).unwrap_or_default()
                    ),
                    (_, 1) => {
                        "CUDA0, every layer, the vision projector and the output layer".to_owned()
                    }
                    (0, _) => "CUDA0 and the vision projector".to_owned(),
                    (last, count) if last + 1 == count => {
                        format!("CUDA{last} and the output layer")
                    }
                    (middle, _) => format!("CUDA{middle}"),
                };
                format!("{holds}{}", if display { "; drives a display" } else { "" })
            }
            None => match selection
                .excluded
                .iter()
                .find(|gpu| gpu.device.uuid == device.uuid)
            {
                Some(gpu)
                    if gpu.reason == Exclusion::NotChosen && !choice.includes(&device.uuid) =>
                {
                    "not chosen in capacity.gpus".to_owned()
                }
                Some(gpu) => {
                    notice = true;
                    format!("not used, {}", gpu.reason_for(choice))
                }
                None => "not used".to_owned(),
            },
        };
        detail.push_str(&format!(" {label}, {}, {memory}: {role}.", device.name));
    }
    for uuid in &selection.missing {
        detail.push_str(&format!(
            " {} is chosen in capacity.gpus but the NVIDIA driver does not list it.",
            HostFact::short_gpu_uuid(uuid)
        ));
    }
    (if notice { Status::Notice } else { Status::Ok }, detail)
}

#[cfg(test)]
mod tests;
