//! The driver runs only in background jobs, never while opening the editor,
//! rendering a page or checking an individual key press.

use super::connect;
use quip_runtime::{
    ExecutionSettings, RuntimePaths, Settings,
    capacity::{
        CapacityTarget, ContextCapacity, GpuPacking, GpuPreview, HostFact, IgnoredReceipt, grouped,
        host::{
            DetectedGpus, Exclusion, GpuChoice, GpuFacts, GpuSelection, GpuSetFacts, HostFacts,
            LLAMA_GPU, NvidiaSmi,
            choice::lowercase_uuid,
            gpu::{GpuDetails, GpuDevice},
        },
        utc_date,
    },
};
use quip_tui::settings::{
    GpuAvailability, GpuCapacity, GpuDraft, GpuFuture, GpuInventoryView, GpuRow,
};
use quip_types::{EngineBackend, EngineStatus};

pub(super) fn supported(settings: &Settings) -> bool {
    cfg!(all(target_os = "linux", target_arch = "x86_64"))
        && matches!(settings.execution, ExecutionSettings::ManagedLlamaCpp(_))
}

pub(super) fn draft(settings: &Settings) -> Option<GpuDraft> {
    supported(settings).then(|| from_choice(&settings.capacity.gpus))
}

pub(crate) fn from_choice(choice: &GpuChoice) -> GpuDraft {
    match choice {
        GpuChoice::All => GpuDraft::All,
        GpuChoice::Listed(ids) => {
            let mut sorted = ids.clone();
            sorted.sort_unstable();
            GpuDraft::Listed(sorted)
        }
        GpuChoice::Budgets(limits) => GpuDraft::Budgets(limits.clone()),
    }
}

pub(crate) fn choice(edit: &GpuDraft) -> GpuChoice {
    match edit {
        GpuDraft::All => GpuChoice::All,
        GpuDraft::Listed(ids) => GpuChoice::listed(ids),
        GpuDraft::Budgets(limits) => GpuChoice::budgets(limits.clone()),
    }
}

pub(super) fn apply(settings: &mut Settings, edit: Option<&GpuDraft>) -> Result<(), String> {
    if let Some(edit) = edit {
        let saved =
            draft(settings).ok_or("GPU selection requires managed llama.cpp on x86_64 Linux.")?;
        if *edit != saved {
            let choice = choice(edit);
            choice.validate()?;
            settings.capacity.gpus = choice;
        }
    }
    Ok(())
}

async fn detect(
    paths: &RuntimePaths,
    settings: &Settings,
) -> Result<(HostFacts, DetectedGpus), String> {
    let ExecutionSettings::ManagedLlamaCpp(managed) = &settings.execution else {
        return Err("Only managed llama.cpp can choose GPUs.".into());
    };
    let state = paths.state.clone();
    let options = managed.gpu_options();
    let choice = settings.capacity.gpus.clone();
    tokio::task::spawn_blocking(move || {
        let host = HostFacts::detect();
        let read = GpuSetFacts::detect(&state, &host, &NvidiaSmi::system(), options, &choice)
            .map_err(|error| format!("could not read nvidia-smi ({error})"))?;
        Ok((host, read))
    })
    .await
    .map_err(|_| "The GPU check was interrupted.".to_string())?
}

fn check(read: &DetectedGpus) -> Result<(), String> {
    if !read.choice.is_all()
        && let Some(gpu) = read.selection.excluded.iter().find(|gpu| {
            read.choice.includes(&gpu.device.uuid) && matches!(gpu.reason, Exclusion::Ineligible(_))
        })
    {
        return Err(format!(
            "{} cannot run the model ({}). Reopen /model.",
            gpu.label(),
            gpu.reason.text()
        ));
    }
    if read.selection.launched().is_empty() {
        return Err(
            "Choose at least one GPU this host can use. Reopen /model to refresh the list.".into(),
        );
    }
    Ok(())
}

/// A device can disappear or change compute mode between opening the
/// editor and saving. Refuse an unusable choice before the first write.
pub(crate) async fn validate(paths: &RuntimePaths, settings: &Settings) -> Result<(), String> {
    let (_, read) = detect(paths, settings).await?;
    check(&read)
}

pub(crate) fn inventory(paths: RuntimePaths, settings: Settings) -> Option<GpuFuture> {
    if !supported(&settings) {
        return None;
    }
    Some(Box::pin(async move {
        let status = async {
            let (mut client, _) = connect(&paths).await.ok()?;
            crate::engine_status(&mut client).await
        };
        let (devices, status) = tokio::join!(detect(&paths, &settings), status);
        let (host, read) = devices?;
        Ok(view(paths, settings, host, read, status))
    }))
}

fn rows(read: &DetectedGpus) -> Vec<GpuRow> {
    let row = |gpu: &GpuDevice, details: Option<&GpuDetails>, availability| {
        let index = details.and_then(|device| device.index);
        let label = HostFact::gpu_short_label(index, &gpu.uuid);
        // A selected device may already reflect a saved limit. Sliders start
        // from the physical inventory so editing a limit never reapplies it.
        let memory_total_mib = read
            .devices
            .iter()
            .find(|device| device.uuid.eq_ignore_ascii_case(&gpu.uuid))
            .and_then(|device| device.memory_total_mib);
        let mut description = gpu.name.clone();
        if index.is_some() {
            description.push_str(&format!(" · {}", HostFact::short_gpu_uuid(&gpu.uuid)));
        }
        (
            index.unwrap_or(u32::MAX),
            GpuRow {
                uuid: lowercase_uuid(&gpu.uuid),
                label,
                description,
                memory_total_mib,
                availability,
            },
        )
    };
    let selection = &read.selection;
    let mut listed: Vec<_> = selection
        .used
        .iter()
        .map(|gpu| row(&gpu.device, gpu.details.as_ref(), GpuAvailability::Eligible))
        .chain(selection.excluded.iter().map(|gpu| {
            row(
                &gpu.device,
                gpu.details.as_ref(),
                match &gpu.reason {
                    Exclusion::NotChosen => GpuAvailability::Eligible,
                    Exclusion::Ineligible(reason) => GpuAvailability::Ineligible(reason.clone()),
                },
            )
        }))
        .collect();
    listed.sort_by_key(|(index, _)| *index);
    listed
        .into_iter()
        .map(|(_, row)| row)
        .chain(selection.missing.iter().map(|uuid| GpuRow {
            uuid: uuid.clone(),
            label: HostFact::short_gpu_uuid(uuid),
            description: String::new(),
            memory_total_mib: None,
            availability: GpuAvailability::Missing,
        }))
        .collect()
}

fn short_label(label: &str) -> String {
    label
        .split_once(" (GPU-")
        .map_or(label, |(name, _)| name)
        .to_owned()
}

fn active(status: &EngineStatus, rows: &[GpuRow]) -> Option<Vec<String>> {
    if status.process_id.is_none() {
        return Some(Vec::new());
    }
    if !status.gpus.is_empty() {
        return Some(status.gpus.iter().map(|label| short_label(label)).collect());
    }
    // One-device launches (and older daemons) omit the list. Only a
    // single listed device can be inferred unambiguously.
    let mut listed = rows
        .iter()
        .filter(|row| !matches!(row.availability, GpuAvailability::Missing));
    let first = listed.next()?;
    listed.next().is_none().then(|| vec![first.label.clone()])
}

fn view(
    paths: RuntimePaths,
    settings: Settings,
    host: HostFacts,
    read: DetectedGpus,
    status: Option<EngineStatus>,
) -> GpuInventoryView {
    let rows = rows(&read);
    let status = status.filter(|status| status.backend == EngineBackend::LlamaCpp);
    let active = status.as_ref().and_then(|status| active(status, &rows));
    let pending = status
        .as_ref()
        .and_then(|status| status.next_gpus.as_ref())
        .map(|next| {
            let labels: Vec<_> = next.gpus.iter().map(|label| short_label(label)).collect();
            let target = match labels.as_slice() {
                [] => {
                    return next
                        .blocked
                        .clone()
                        .unwrap_or_else(|| "A GPU switch is pending.".into());
                }
                [a, b] => format!("{a} and {b}"),
                _ => labels.join(", "),
            };
            if let Some(reason) = &next.blocked {
                format!("Switch to {target} is waiting. {reason}")
            } else if next.waiting_for == quip_types::NextGpus::SWITCHING {
                format!("Switching the engine to {target}.")
            } else if next.waiting_for == "the engine to start" {
                format!("The next start will use {target}.")
            } else {
                format!("Switching to {target} when the engine is next idle.")
            }
        });
    let hardware_probe = match resolve(&paths, &settings, &host, read.facts()) {
        None => "no usable GPU choice".into(),
        Some((limit, _, _)) => match limit.measured {
            Some(measured) => format!(
                "measured {}, {} tokens",
                utc_date(measured.at_ms),
                grouped(measured.tokens)
            ),
            None if matches!(limit.ignored, Some(IgnoredReceipt::Stale(_))) => {
                "stale: measured for another host or profile".into()
            }
            None => "not measured".into(),
        },
    };
    GpuInventoryView {
        rows,
        active,
        pending,
        error: status.and_then(|status| status.gpu_switch_error),
        hardware_probe,
        capacity: Box::new(move |edit, model| {
            let mut desired = settings.clone();
            let ExecutionSettings::ManagedLlamaCpp(managed) = &mut desired.execution else {
                unreachable!()
            };
            managed.model = model.to_owned();
            desired.capacity.gpus = choice(edit);
            let selection = LLAMA_GPU.select_all(
                &read.devices,
                read.details.as_deref(),
                managed.gpu_options(),
                &desired.capacity.gpus,
            );
            if selection.launched().is_empty() {
                return GpuCapacity {
                    note: "Select a GPU this host can use.".into(),
                };
            }
            let mut limit = resolve(
                &paths,
                &desired,
                &host,
                GpuSetFacts::for_choice(&selection, &desired.capacity.gpus),
            );
            // GPU facts retain memory limits but drop the qualification
            // flag. The managed launcher serves unqualified devices serially.
            if selection.launched().iter().any(|gpu| gpu.unqualified)
                && let Some((_, _, packing)) = &mut limit
            {
                *packing = None;
            }
            let mut estimate = estimate(limit);
            if let Some(note) = skipped_gpu_note(&selection, &desired.capacity.gpus) {
                estimate.note = format!("{note} {}", estimate.note);
            }
            estimate
        }),
    }
}

type Estimate = (ContextCapacity, Option<String>, Option<GpuPacking>);

/// Use the launcher's own receipt, validation and provisional floor
/// resolution. Never publish a receipt from the settings editor.
fn resolve(
    paths: &RuntimePaths,
    settings: &Settings,
    host: &HostFacts,
    set: GpuSetFacts,
) -> Option<Estimate> {
    if set.used.is_empty() {
        return None;
    }
    let preview =
        CapacityTarget::gpu_preview(settings, &paths.config, host, &GpuFacts::Known(set))?;
    let capacity = preview
        .target
        .resolve_earlier(&paths.state, &host.fingerprint_facts())
        .1;
    let packing = preview.packing(&capacity);
    let warning = (preview.insufficient_budget && capacity.measured.is_none())
        .then(|| insufficient_note(&capacity, &preview));
    Some((capacity, warning, packing))
}

fn estimate(limit: Option<Estimate>) -> GpuCapacity {
    let Some((limit, warning, packing)) = limit else {
        return GpuCapacity {
            note: "No capacity estimate for this model.".into(),
        };
    };
    let with_packing = |detail: String| GpuCapacity {
        note: match packing {
            Some(plan) => format!("{}  {detail}", packing_note(plan)),
            None => detail,
        },
    };
    if let Some(measured) = limit.measured {
        let mut note = format!(
            "Measured for this choice on {} at {} tokens.",
            utc_date(measured.at_ms),
            grouped(measured.tokens)
        );
        if measured.tokens != limit.limit {
            note.push_str(&format!(
                " The current limit is {} tokens.",
                grouped(limit.limit)
            ));
        }
        return with_packing(note);
    }
    if let Some(note) = warning {
        return GpuCapacity { note };
    }
    if !limit.automatic {
        return with_packing(format!(
            "The context is pinned at {} tokens.",
            grouped(limit.limit)
        ));
    }
    let mut provisional = format!("{} tokens", grouped(limit.limit));
    if let Some(floor) = limit.floor.filter(|floor| floor.tokens == limit.limit) {
        let suffix = if floor.gpus == 1 { "GPU" } else { "GPUs" };
        provisional.push_str(&format!(
            ", based on a measurement on {} {suffix}",
            floor.gpus
        ));
    }
    with_packing(format!("Quip estimates {provisional} for this choice."))
}

pub(crate) fn skipped_gpu_note(selection: &GpuSelection, choice: &GpuChoice) -> Option<String> {
    selection.excluded.iter().find_map(|gpu| {
        let reason = gpu.budget_reason(choice)?;
        Some(format!("Skipping {} because {reason}.", gpu.label()))
    })
}

pub(crate) fn insufficient_note(limit: &ContextCapacity, preview: &GpuPreview) -> String {
    if let Some((uuid, percent)) = preview.undersized_share() {
        let mut note = format!(
            "At {percent}%, {} cannot hold its share of the model. Increase the VRAM budget \
             or set 0% to skip this card.",
            HostFact::short_gpu_uuid(uuid)
        );
        if !limit.automatic {
            note.push_str(&format!(
                " The context is pinned at {} tokens.",
                grouped(limit.limit)
            ));
        }
        return note;
    }
    if limit.automatic {
        "The model is unlikely to fit. Increase the VRAM budget or add a GPU.".into()
    } else {
        format!(
            "The pinned {}-token context may not fit. Increase the VRAM budget, add a GPU or lower the pin.",
            grouped(limit.limit)
        )
    }
}

fn packing_note(plan: GpuPacking) -> String {
    let mix = match (plan.large, plan.small) {
        (0, n) => format!("{n} × 128K"),
        (n, 0) => format!("{n} × 256K"),
        (a, b) => format!("{a} × 256K + {b} × 128K"),
    };
    if plan.large > 0 && plan.small_only > 1 {
        format!("Estimated fit: {mix} or {} × 128K.", plan.small_only)
    } else {
        format!("Estimated fit: {mix}.")
    }
}

#[cfg(test)]
mod tests;
